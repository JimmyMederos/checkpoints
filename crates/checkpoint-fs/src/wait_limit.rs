//! A limit on how long a file system call may wait for ANOTHER PROGRAM.
//!
//! On Windows a program can hold an oplock (a lease) on a file or folder: an
//! open, a delete or a rename that conflicts with it makes the system ask
//! that program to let go, and then WAITS for its answer. A program that
//! never answers makes the call wait for ever. Nothing on Linux or macOS
//! does this, so there every function here only runs what it is given.
//!
//! What holds, for a command (a process is one command):
//!
//! - One wait is ended after [`Limits::one`], 40 seconds. A program on
//!   another computer, through a share, has up to 35 seconds to answer before
//!   the server answers for it, so whatever answers at all is in time. What
//!   was asked for has then not happened, and the error is a
//!   [`crate::backend::HeldUp`], which reads `fs/held-open`.
//! - All the waits of the command that ran out come to [`Limits::all`] at
//!   most, 120 seconds, however many files there are. Waits that ran out side
//!   by side on several threads count once; those still under way when the
//!   last second is used up end within their own 40, so with threads it is
//!   160. Waits that were answered cost nothing. After that nothing waits any
//!   more: an open that another program would have to allow is refused at
//!   once, and a call that cannot be made without the risk is not made.
//! - A quarter of one wait, 10 seconds, is kept back for the step that leaves
//!   things whole ([`with_reserve`]): the rename back of what was moved, and the
//!   placing of a new file whose old one has gone. All of those together get it
//!   once, so the totals are 130 and 170 at the very most.
//! - Until then a later wait gets its 40 seconds too: that one program did
//!   not answer says nothing about the next one, which a virus scanner or a
//!   share may hold for ten.
//! - Only a wait for another program is ended. An open first asks without
//!   waiting (`FILE_COMPLETE_IF_OPLOCKED`), and only when a lease is in the
//!   way is it made again with the limit. An open that is slow for any other
//!   reason (a scanner reads the file first, a disk spins up) takes as long as
//!   it takes, as it always did. A delete and a rename have no such question;
//!   they are ended after the limit whatever they wait for, and the error does
//!   not claim to know. So do the calls that go through [`bounded`] by path.
//! - Many files are asked at once where that can be ([`Patience`], the
//!   preflight of a restore): every program is told, and then all of them
//!   together get the 40 seconds.
//!
//! The state is the process's. [`within`] gives the thread that calls it
//! limits and an account of its own while a function runs, for tests: nothing
//! of it is seen by another thread or by what runs after it.
//!
//! Not covered: the server's side of a share takes no such question, so an
//! open there waits until the server answers for the program (35 seconds), as
//! it did before there was a limit.

use std::io;
use std::time::{Duration, Instant};

use crate::backend::HeldUp;

/// See the module's documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The longest one call waits.
    pub one: Duration,
    /// What all the waits that ran out come to at most.
    pub all: Duration,
}

impl Limits {
    pub const COMMAND: Limits = Limits {
        one: Duration::from_secs(40),
        all: Duration::from_secs(120),
    };
}

/// What has been spent on waits that ran out, as times that do not overlap.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct Account {
    limits: Limits,
    spent: Vec<(Instant, Instant)>,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
impl Account {
    pub(crate) const fn new(limits: Limits) -> Account {
        Account {
            limits,
            spent: Vec::new(),
        }
    }

    fn total(&self) -> Duration {
        self.spent.iter().map(|(from, to)| *to - *from).sum()
    }

    /// How long the next wait may be; `None` when none may. `reserve`: what
    /// is kept back counts too.
    pub(crate) fn next(&self, reserve: bool) -> Option<Duration> {
        let kept = if reserve {
            self.limits.one / 4
        } else {
            Duration::ZERO
        };
        let left = (self.limits.all + kept).saturating_sub(self.total());
        (!left.is_zero()).then(|| left.min(self.limits.one))
    }

    /// A wait began at `from` and was given up at `to`.
    pub(crate) fn ran_out(&mut self, from: Instant, to: Instant) {
        let (mut from, mut to) = (from, to.max(from));
        self.spent.retain(|&(other_from, other_to)| {
            let apart = other_to < from || to < other_from;
            if !apart {
                from = from.min(other_from);
                to = to.max(other_to);
            }
            apart
        });
        self.spent.push((from, to));
    }
}

/// Run `call`, whose wait for another program ends when the limit is over.
///
/// For a delete, a rename, or the read of one small file by its path: the
/// limit is on the whole of `call`. An open by handle does better (see the
/// module's documentation). Once nothing may wait any more, `call` is not
/// made at all.
pub fn bounded<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    return crate::backend::windows_impl::bounded(call);
    #[cfg(not(windows))]
    call()
}

/// Run `call`, a step that leaves things whole after another one failed or
/// before anything else can: it may still wait when the command otherwise may
/// not, for what is kept back for that (see the module's documentation).
pub fn with_reserve<T>(call: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    return crate::backend::windows_impl::with_reserve(call);
    #[cfg(not(windows))]
    call()
}

/// Run `call` without waiting for any other program: what one would have to
/// allow is refused at once, as when the command may not wait any more. For
/// what is only looked at, and not needed. The command's account is neither
/// asked nor charged.
pub fn without_waiting<T>(call: impl FnOnce() -> T) -> T {
    let none = Limits {
        one: Duration::ZERO,
        all: Duration::ZERO,
    };
    within(none, call)
}

/// Run `call` with `limits` and an account of its own for what this thread
/// waits in it; a thread that `call` starts has the process's. An inner one
/// replaces the outer one until it returns. Tests only: a command has one
/// account, or its total would have no bound.
#[doc(hidden)]
pub fn within<T>(limits: Limits, call: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    return crate::backend::windows_impl::within_limits(limits, call);
    #[cfg(not(windows))]
    {
        let _ = limits;
        call()
    }
}

/// One wait for the answer of many programs, which were all asked before it
/// began: it lasts as long as any other one.
pub struct Patience {
    began: Instant,
    until: Instant,
}

impl Patience {
    /// From now on, as long as any other wait.
    pub fn begin() -> Patience {
        Patience::lasting(next_wait())
    }

    pub fn lasting(limit: Duration) -> Patience {
        let began = Instant::now();
        Patience {
            began,
            until: began + limit,
        }
    }

    pub fn is_over(&self) -> bool {
        Instant::now() >= self.until
    }

    /// Somebody did not answer. How long they had.
    pub fn ran_out(self) -> Duration {
        let now = Instant::now();
        #[cfg(windows)]
        crate::backend::windows_impl::charge_wait(self.began, now);
        now - self.began
    }
}

/// The longest wait that may begin now on this thread; zero: none may.
#[doc(hidden)]
pub fn next_wait() -> Duration {
    #[cfg(windows)]
    return crate::backend::windows_impl::next_wait().unwrap_or_default();
    #[cfg(not(windows))]
    Limits::COMMAND.one
}

/// Does this error say that a call was given up, or not made, because another
/// program did not let go?
pub fn is_held_up(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<HeldUp>().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// `(from, to)` in seconds, each given up at `to`, in that order.
    fn account(waits: &[(u32, u32)]) -> Account {
        let start = Instant::now();
        let mut account = Account::new(Limits::COMMAND);
        for (from, to) in waits {
            account.ran_out(start + SECOND * *from, start + SECOND * *to);
        }
        account
    }

    #[test]
    fn one_wait_that_ran_out_does_not_shorten_the_next() {
        assert_eq!(account(&[]).next(false), Some(40 * SECOND));
        assert_eq!(account(&[(0, 40)]).next(false), Some(40 * SECOND));
        assert_eq!(account(&[(0, 40), (50, 90)]).next(false), Some(40 * SECOND));
    }

    #[test]
    fn all_the_waits_together_have_a_fixed_bound() {
        assert_eq!(account(&[(0, 40), (50, 90), (90, 120)]).next(false), {
            Some(10 * SECOND)
        });
        assert_eq!(account(&[(0, 40), (50, 90), (90, 130)]).next(false), None);
        // A thousand files, one after another.
        let start = Instant::now();
        let mut account = Account::new(Limits::COMMAND);
        let mut now = start;
        for _ in 0..1000 {
            let Some(wait) = account.next(false) else {
                continue;
            };
            account.ran_out(now, now + wait);
            now += wait;
        }
        assert_eq!(now - start, 120 * SECOND);
    }

    #[test]
    fn what_is_kept_back_is_there_once() {
        let spent = account(&[(0, 40), (50, 90), (90, 130)]);
        assert_eq!((spent.next(false), spent.next(true)), {
            (None, Some(10 * SECOND))
        });
        let gone = account(&[(0, 40), (50, 90), (90, 130), (130, 140)]);
        assert_eq!(gone.next(true), None);
        // And no one wait is longer for it.
        assert_eq!(account(&[]).next(true), Some(40 * SECOND));
    }

    #[test]
    fn waits_side_by_side_count_once() {
        // Eight threads, one stuck program.
        assert_eq!(account(&[(0, 40); 8]).total(), 40 * SECOND);
        assert_eq!(account(&[(0, 40), (10, 50)]).total(), 50 * SECOND);
        // The last one began before both others and covers the gap.
        let covers = account(&[(10, 20), (30, 40), (5, 45)]);
        assert_eq!((covers.total(), covers.spent.len()), (40 * SECOND, 1));
    }
}
