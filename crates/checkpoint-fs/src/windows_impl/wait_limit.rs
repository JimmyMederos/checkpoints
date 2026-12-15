//! The watchdog behind [`crate::wait_limit`]: it ends a file system call
//! that waits for another program's answer to an oplock break.
//!
//! `CancelSynchronousIo` ends every one of these waits, and the call then
//! fails with nothing done (measured, and tested). It acts on whatever the
//! thread is waiting in at that moment, so it is only ever called while the
//! thread is known to be inside [`bounded`]: a thread leaves by taking the
//! lock the watchdog holds while it cancels.
//!
//! An open can ask first, without waiting ([`open`]): most opens meet no
//! lease and are never near the watchdog. A delete and a rename wait too
//! (measured: the delete of a file under a read-handle lease, the rename of a
//! tree with one anywhere beneath it), and have no such question.

use std::cell::{Cell, RefCell};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::LocalKey;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread};
use windows_sys::Win32::System::IO::CancelSynchronousIo;

use crate::backend::HeldUp;
use crate::wait_limit::{Account, Limits};

/// ERROR_OPERATION_ABORTED: what a cancelled call answers.
const ABORTED: i32 = 995;
/// ERROR_SHARING_VIOLATION.
const SHARING_VIOLATION: i32 = 32;
/// ERROR_OPLOCK_BREAK_IN_PROGRESS.
const BREAK_IN_PROGRESS: i32 = 742;
/// How soon an overdue thread is tried again: it may have been between two
/// waits.
const AGAIN: Duration = Duration::from_millis(50);
/// Long enough for an open that waits for nobody, when the question is only
/// whether it would wait.
const A_MOMENT: Duration = Duration::from_millis(100);

type Shared = Arc<Mutex<Account>>;

thread_local! {
    /// A real handle to this thread (`GetCurrentThread` is a pseudo one).
    static THREAD: io::Result<Arc<OwnedHandle>> = this_thread();
    /// The account of the innermost [`within_limits`] on this thread.
    static OWN: RefCell<Option<Shared>> = const { RefCell::new(None) };
    /// Inside [`answer_now`]: an open is the plain one, and only that.
    static PLAIN: Cell<bool> = const { Cell::new(false) };
    /// Inside [`with_reserve`].
    static RESERVE: Cell<bool> = const { Cell::new(false) };
}

/// A thread that is inside [`bounded`].
struct Inside {
    thread: Arc<OwnedHandle>,
    until: Instant,
    ended: bool,
}

#[derive(Default)]
struct Watch {
    inside: Vec<Inside>,
    /// When the watchdog looks next by itself; `None`: when it is woken.
    looks_at: Option<Instant>,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch {
    inside: Vec::new(),
    looks_at: None,
});
static WAKE: Condvar = Condvar::new();
static WATCHDOG: OnceLock<Result<(), String>> = OnceLock::new();

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn this_thread() -> io::Result<Arc<OwnedHandle>> {
    let mut thread: HANDLE = ptr::null_mut();
    // Safety: both pseudo handles are always valid, and `thread` is a live
    // out-param.
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentThread(),
            GetCurrentProcess(),
            &mut thread,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // Safety: a fresh handle, whose ownership passes on.
    Ok(Arc::new(unsafe { OwnedHandle::from_raw_handle(thread) }))
}

/// End the overdue waits, and sleep until the next one is due.
fn watch() {
    let mut watch = lock(&WATCH);
    loop {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        for inside in &mut watch.inside {
            let mut due = inside.until;
            if now >= due {
                // Safety: a live handle to a thread of this process; the lock
                // held here keeps that thread inside.
                if unsafe { CancelSynchronousIo(inside.thread.as_raw_handle() as HANDLE) } != 0 {
                    inside.ended = true;
                }
                due = now + AGAIN;
            }
            next = Some(next.map_or(due, |next| next.min(due)));
        }
        watch.looks_at = next;
        watch = match next {
            None => WAKE.wait(watch).unwrap_or_else(PoisonError::into_inner),
            Some(next) => {
                let wait = next.saturating_duration_since(Instant::now());
                WAKE.wait_timeout(watch, wait)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0
            }
        };
    }
}

/// Without the watchdog a call could wait for ever, so it is not made.
fn watchdog() -> io::Result<()> {
    WATCHDOG
        .get_or_init(|| {
            std::thread::Builder::new()
                .name("ckpt-wait-limit".into())
                .spawn(watch)
                .map(drop)
                .map_err(|e| e.to_string())
        })
        .clone()
        .map_err(|why| {
            io::Error::other(format!(
                "cannot start the thread that keeps a file system call from waiting for ever: {why}"
            ))
        })
}

/// The process's account, or the one this thread has for now.
fn account() -> Shared {
    static PROCESS: OnceLock<Shared> = OnceLock::new();
    let own = OWN.try_with(|own| own.borrow().clone()).ok().flatten();
    own.unwrap_or_else(|| {
        let process = PROCESS.get_or_init(|| {
            let limits = match checkpoint_format::seam::test_wait_limit_ms() {
                None => Limits::COMMAND,
                Some(ms) => Limits {
                    one: Duration::from_millis(ms),
                    all: 3 * Duration::from_millis(ms),
                },
            };
            Arc::new(Mutex::new(Account::new(limits)))
        });
        Arc::clone(process)
    })
}

/// See [`crate::wait_limit::within`].
pub(crate) fn within_limits<T>(limits: Limits, call: impl FnOnce() -> T) -> T {
    /// The one before, whatever `call` does.
    struct Before(Option<Shared>);
    impl Drop for Before {
        fn drop(&mut self) {
            OWN.with(|own| *own.borrow_mut() = self.0.take());
        }
    }
    let mine = Arc::new(Mutex::new(Account::new(limits)));
    let _before = Before(OWN.with(|own| own.borrow_mut().replace(mine)));
    call()
}

/// The longest wait that may begin now; `None`: none may.
pub(crate) fn next_wait() -> Option<Duration> {
    lock(&account()).next(RESERVE.get())
}

/// `call` with `flag` set, however it ends.
fn flagged<T>(flag: &'static LocalKey<Cell<bool>>, call: impl FnOnce() -> T) -> T {
    struct Before(&'static LocalKey<Cell<bool>>, bool);
    impl Drop for Before {
        fn drop(&mut self) {
            self.0.set(self.1);
        }
    }
    let _before = Before(flag, flag.replace(true));
    call()
}

/// See [`crate::wait_limit::with_reserve`].
pub(crate) fn with_reserve<T>(call: impl FnOnce() -> T) -> T {
    flagged(&RESERVE, call)
}

/// A wait that began at `from` was given up at `to`.
pub(crate) fn charge_wait(from: Instant, to: Instant) {
    lock(&account()).ran_out(from, to);
}

fn held_up(held_up: HeldUp) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, held_up)
}

/// When a wait began, and when it was ended.
type Ended = (Instant, Instant);

/// Run `call` and end its wait after `limit`: its answer, and whether it was
/// ended. An error of its own: the call was not made.
fn at_most<T>(
    limit: Duration,
    call: impl FnOnce() -> io::Result<T>,
) -> io::Result<(io::Result<T>, Option<Ended>)> {
    /// The thread leaves, however `call` ended.
    struct Leave<'a>(&'a Arc<OwnedHandle>);
    impl Leave<'_> {
        fn out(&self) -> bool {
            let mut watch = lock(&WATCH);
            let at = watch
                .inside
                .iter()
                .position(|inside| Arc::ptr_eq(&inside.thread, self.0));
            at.is_some_and(|at| watch.inside.swap_remove(at).ended)
        }

        fn now(self) -> bool {
            let ended = self.out();
            std::mem::forget(self);
            ended
        }
    }
    impl Drop for Leave<'_> {
        fn drop(&mut self) {
            self.out();
        }
    }

    watchdog()?;
    let thread = THREAD
        .try_with(|thread| match thread {
            Ok(thread) => Ok(Arc::clone(thread)),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        })
        // The thread is ending and its own one is gone.
        .unwrap_or_else(|_| this_thread())?;
    let from = Instant::now();
    let until = from + limit;
    {
        let mut watch = lock(&WATCH);
        let already = |inside: &Inside| Arc::ptr_eq(&inside.thread, &thread);
        if watch.inside.iter().any(already) {
            // Inside another one: that one's limit holds, and it reports.
            drop(watch);
            return Ok((call(), None));
        }
        watch.inside.push(Inside {
            thread: Arc::clone(&thread),
            until,
            ended: false,
        });
        // Rarely: the waits before this one end sooner.
        if watch.looks_at.is_none_or(|at| at > until) {
            WAKE.notify_one();
        }
    }
    let leave = Leave(&thread);
    let answer = call();
    let ended = leave.now();
    let aborted = matches!(&answer, Err(e) if e.raw_os_error() == Some(ABORTED));
    let took = (ended && aborted).then(|| (from, Instant::now()));
    Ok((answer, took))
}

/// See [`crate::wait_limit::bounded`]. `asked`: another program is known to
/// be what the call waits for.
fn bounded_as<T>(asked: bool, call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let Some(limit) = next_wait() else {
        return Err(held_up(HeldUp::NotWaited { asked }));
    };
    match at_most(limit, call)? {
        (_, Some((from, to))) => {
            charge_wait(from, to);
            let waited = to - from;
            Err(held_up(HeldUp::RanOut { waited, asked }))
        }
        (answer, None) => answer,
    }
}

pub(crate) fn bounded<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    bounded_as(false, call)
}

/// An open that may meet another program's lease: `open(false)` is the open,
/// `open(true)` the same with `FILE_COMPLETE_IF_OPLOCKED`, which never waits
/// for the program.
///
/// That one is made first. It answers as the plain one does unless a lease is
/// in the way. Then the program has been told, and the answer is
/// `ERROR_OPLOCK_BREAK_IN_PROGRESS`, or, when the open and the program's own
/// do not share, a sharing violation, which says nothing of a lease
/// (measured: no hint of one comes with it). The plain open tells the two
/// apart: it waits only for a lease.
pub(super) fn open<T>(open: impl Fn(bool) -> io::Result<T>) -> io::Result<T> {
    if PLAIN.get() {
        return open(false);
    }
    let first = open(true);
    let asked = match &first {
        Err(e) if e.raw_os_error() == Some(BREAK_IN_PROGRESS) => true,
        Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => false,
        _ => return first,
    };
    match bounded_as(asked, || open(false)) {
        // Nothing may wait any more. A sharing violation is an answer.
        Err(e) if !asked && is_not_waited(&e) => first,
        answer => answer,
    }
}

fn is_not_waited(error: &io::Error) -> bool {
    let inner = error.get_ref().and_then(|inner| inner.downcast_ref());
    matches!(inner, Some(HeldUp::NotWaited { .. }))
}

/// What the plain open `call` would do: its answer, or `None` when it does
/// not come at once because it waits for another program, who was asked.
/// `call` is that one open and nothing else, which could be what is slow.
/// Whether the command may still wait does not matter: this is no wait.
pub(super) fn answer_now<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<Option<T>> {
    match flagged(&PLAIN, || at_most(A_MOMENT, call))? {
        (_, Some(_)) => Ok(None),
        (answer, None) => answer.map(Some),
    }
}
