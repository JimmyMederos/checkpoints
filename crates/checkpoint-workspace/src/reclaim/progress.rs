//! Saying what a long reclaim is doing. Off unless a caller turns it on.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// A step that takes longer is named, and again every `AGAIN`.
const QUIET: Duration = Duration::from_secs(2);
const AGAIN: Duration = Duration::from_secs(10);

struct Now {
    what: &'static str,
    since: Instant,
    next: Instant,
}

static ON: AtomicBool = AtomicBool::new(false);
static NOW: Mutex<Option<Now>> = Mutex::new(None);
/// How far the step is, when it counts.
static DONE: AtomicU64 = AtomicU64::new(0);

fn now() -> MutexGuard<'static, Option<Now>> {
    NOW.lock().unwrap_or_else(PoisonError::into_inner)
}

/// While this lives, a step that takes more than two seconds is handed to
/// `say`, from a thread of its own.
///
/// The thread ends by itself once this is dropped. It is not waited for: `say`
/// may be waiting for something its caller holds (the lock of standard error,
/// which `ckpt` takes for its whole run), and then neither would go on.
#[must_use]
pub struct Shown {
    _stop: Sender<()>,
}

pub fn show(say: impl Fn(&str) + Send + 'static) -> Shown {
    let (stop, stopped) = channel();
    let thread = std::thread::Builder::new()
        .name("ckpt-progress".into())
        .spawn(move || {
            while stopped.recv_timeout(Duration::from_millis(250)) == Err(RecvTimeoutError::Timeout)
            {
                if let Some(line) = due(Instant::now()) {
                    say(&line);
                }
            }
        })
        .ok();
    ON.store(thread.is_some(), Ordering::Relaxed);
    Shown { _stop: stop }
}

impl Drop for Shown {
    fn drop(&mut self) {
        ON.store(false, Ordering::Relaxed);
        *now() = None;
    }
}

fn due(at: Instant) -> Option<String> {
    let mut now = now();
    let step = now.as_mut()?;
    if at < step.next {
        return None;
    }
    step.next = at + AGAIN;
    let seconds = at.duration_since(step.since).as_secs();
    let done = match DONE.load(Ordering::Relaxed) {
        0 => String::new(),
        n => format!(", {n} done"),
    };
    Some(format!("{} ({seconds} s{done})", step.what))
}

/// The step that begins here and ends when this is dropped.
pub(crate) struct Step(());

pub(crate) fn step(what: &'static str) -> Step {
    if ON.load(Ordering::Relaxed) {
        DONE.store(0, Ordering::Relaxed);
        let since = Instant::now();
        *now() = Some(Now {
            what,
            since,
            next: since + QUIET,
        });
    }
    Step(())
}

/// The step has dealt with `n` entries.
pub(crate) fn done(n: u64) {
    DONE.store(n, Ordering::Relaxed);
}

impl Drop for Step {
    fn drop(&mut self) {
        if ON.load(Ordering::Relaxed) {
            *now() = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_is_named_after_two_seconds_and_then_every_ten() {
        ON.store(true, Ordering::Relaxed);
        let begun = Instant::now();
        let deleting = step("deleting the tree");
        assert_eq!(due(begun + Duration::from_secs(1)), None);
        done(1200);
        let second = Duration::from_secs(1);
        assert_eq!(
            due(begun + 3 * second).as_deref(),
            Some("deleting the tree (2 s, 1200 done)")
        );
        assert_eq!(due(begun + 9 * second), None);
        assert!(due(begun + 14 * second).is_some());
        drop(deleting);
        assert_eq!(due(begun + 60 * second), None);
        ON.store(false, Ordering::Relaxed);

        // What `say` waits for may be held by the thread that drops `Shown`:
        // neither may then wait for the other. (Here and not in a test of its
        // own: the step is the process's.)
        let (reached, waits) = channel();
        let held: &'static Mutex<()> = Box::leak(Box::default());
        let here = held.lock().unwrap();
        let shown = show(move |_| {
            let _ = reached.send(());
            drop(held.lock());
        });
        let slow = step("deleting the tree");
        waits.recv_timeout(30 * second).unwrap();
        drop(slow);
        drop(shown);
        drop(here);
    }
}
