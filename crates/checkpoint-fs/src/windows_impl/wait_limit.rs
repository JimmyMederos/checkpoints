//! The watchdog behind [`crate::wait_limit`]: it ends a file system call
//! that waits for another program's answer to an oplock break.
//!
//! Why not `FILE_COMPLETE_IF_OPLOCKED`: with that option the open does not
//! wait at all, so a program that would have let go in a moment (a virus
//! scanner, an indexer) makes it fail, and for an open that keeps writers out
//! the answer is a plain sharing violation, the same as for a program that
//! really writes. There is no such option for a delete or a rename, which
//! wait too (measured: the delete of a file under a read-handle lease, the
//! rename of a tree with one anywhere beneath it).
//!
//! `CancelSynchronousIo` ends every one of these waits, and the call then
//! fails with nothing done (measured, and tested). It acts on whatever the
//! thread is waiting in at that moment, so it is only ever called while the
//! thread is known to be inside [`bounded`]: a thread leaves by taking the
//! lock the watchdog holds while it cancels.

use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS, HANDLE};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread};
use windows_sys::Win32::System::IO::CancelSynchronousIo;

use crate::backend::HeldUp;

/// ERROR_OPERATION_ABORTED: what a cancelled call answers.
const ABORTED: i32 = 995;
/// See [`crate::wait_limit::bounded`].
const LIMITS: (Duration, Duration) = (Duration::from_secs(40), Duration::from_secs(2));
/// How often the watchdog looks while a thread is inside, and while none is.
const LOOK: Duration = Duration::from_millis(50);
const IDLE_LOOK: Duration = Duration::from_millis(200);

static LIMITS_NOW: Mutex<(Duration, Duration)> = Mutex::new(LIMITS);
/// Has a wait of this process run out? The program that let it is still
/// there, and may hold thousands of files.
static RAN_OUT: AtomicBool = AtomicBool::new(false);
static SLOTS: Mutex<Vec<Weak<Slot>>> = Mutex::new(Vec::new());
static WATCHDOG: OnceLock<Result<(), String>> = OnceLock::new();

thread_local! {
    static SLOT: io::Result<Arc<Slot>> = Slot::new();
}

/// One thread that uses [`bounded`].
struct Slot {
    /// A real handle to the thread (`GetCurrentThread` is a pseudo one). A
    /// `File` only because that closes it.
    thread: File,
    inside: Mutex<Option<Inside>>,
}

/// The thread is inside [`bounded`].
#[derive(Clone, Copy)]
struct Inside {
    since: Instant,
    until: Instant,
    cancelled: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Slot {
    fn new() -> io::Result<Arc<Slot>> {
        let mut thread: HANDLE = ptr::null_mut();
        // Safety: both pseudo handles are always valid, and `thread` is a
        // live out-param.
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
        let slot = Arc::new(Slot {
            // Safety: a fresh handle, whose ownership passes to the File.
            thread: unsafe { File::from_raw_handle(thread) },
            inside: Mutex::new(None),
        });
        lock(&SLOTS).push(Arc::downgrade(&slot));
        Ok(slot)
    }
}

/// End the overdue waits. Answers whether any thread is inside.
fn look() -> bool {
    let slots: Vec<Arc<Slot>> = {
        let mut slots = lock(&SLOTS);
        slots.retain(|slot| slot.strong_count() > 0);
        slots.iter().filter_map(Weak::upgrade).collect()
    };
    let now = Instant::now();
    let mut any = false;
    for slot in slots {
        let mut inside = lock(&slot.inside);
        let Some(inside) = inside.as_mut() else {
            continue;
        };
        any = true;
        if now < inside.until {
            continue;
        }
        // Again at every look until the thread leaves: it may be between two
        // waits now. Safety: `slot.thread` is a live handle to a thread of
        // this process; the lock held here keeps that thread inside.
        if unsafe { CancelSynchronousIo(slot.thread.as_raw_handle() as HANDLE) } != 0 {
            inside.cancelled = true;
        }
    }
    any
}

/// Without the watchdog a call could wait for ever, so it is not made.
fn watchdog() -> io::Result<()> {
    WATCHDOG
        .get_or_init(|| {
            std::thread::Builder::new()
                .name("ckpt-wait-limit".into())
                .spawn(|| loop {
                    let wait = if look() { LOOK } else { IDLE_LOOK };
                    std::thread::sleep(wait);
                })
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

/// The thread leaves, however `call` ended.
struct Leave<'a>(&'a Slot);

impl Drop for Leave<'_> {
    fn drop(&mut self) {
        *lock(&self.0.inside) = None;
    }
}

/// See [`crate::wait_limit::bounded`]. Inside another one, that one's limit
/// holds.
pub(crate) fn bounded<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    watchdog()?;
    let slot = SLOT
        .try_with(|slot| match slot {
            Ok(slot) => Ok(Arc::clone(slot)),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        })
        // The thread is ending and its own slot is gone.
        .unwrap_or_else(|_| Slot::new())?;
    let leave = {
        let mut inside = lock(&slot.inside);
        if inside.is_some() {
            None
        } else {
            let since = Instant::now();
            *inside = Some(Inside {
                since,
                until: since + limit(),
                cancelled: false,
            });
            Some(Leave(&slot))
        }
    };
    let answer = call();
    let inside = *lock(&slot.inside);
    drop(leave);
    match (answer, inside) {
        (Err(e), Some(inside)) if inside.cancelled && e.raw_os_error() == Some(ABORTED) => {
            RAN_OUT.store(true, Ordering::Relaxed);
            let waited = inside.since.elapsed();
            Err(io::Error::new(io::ErrorKind::TimedOut, HeldUp { waited }))
        }
        (answer, _) => answer,
    }
}

fn limit() -> Duration {
    if let Some(ms) = checkpoint_format::seam::test_wait_limit_ms() {
        return Duration::from_millis(ms);
    }
    let (first, later) = *lock(&LIMITS_NOW);
    if RAN_OUT.load(Ordering::Relaxed) {
        later.min(first)
    } else {
        first
    }
}

/// Set the limits; answers the ones before.
pub(crate) fn set_wait_limits(limits: (Duration, Duration)) -> (Duration, Duration) {
    std::mem::replace(&mut *lock(&LIMITS_NOW), limits)
}
