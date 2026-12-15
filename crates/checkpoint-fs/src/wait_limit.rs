//! A limit on how long one file system call may wait for ANOTHER PROGRAM.
//!
//! On Windows a program can hold an oplock (a lease) on a file or folder: an
//! open, a delete or a rename that conflicts with it makes the system ask
//! that program to let go, and then WAITS for its answer. A program that
//! never answers makes the call wait for ever. Nothing on Linux or macOS
//! does this, so there every function here only runs what it is given.
//!
//! [`bounded`] runs one call (or a few short ones) and ends its wait when the
//! limit is over. What was asked for has then not happened, and the error is
//! a [`crate::backend::HeldUp`], which reads `fs/held-open`.

use std::io;
use std::time::Duration;

use crate::backend::HeldUp;

/// Run `call`, whose waits for another program end when the limit is over:
/// 40 seconds, unless [`limit_waits`] says less. (A program on another
/// computer, through a share, has up to 35 seconds to answer before the
/// server answers for it, so anything that answers at all is in time.) After
/// one wait has run out, later ones of this process get 2 seconds.
///
/// For an open, a delete, a rename, or the read of one small file: the limit
/// is on the whole of `call`.
pub fn bounded<T>(call: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    #[cfg(windows)]
    return crate::backend::windows_impl::bounded(call);
    #[cfg(not(windows))]
    call()
}

/// While the returned value lives, waits of this whole process end after
/// `first`, and after one has run out, after `later`.
#[must_use]
pub fn limit_waits(first: Duration, later: Duration) -> LimitedWaits {
    #[cfg(windows)]
    return LimitedWaits {
        before: crate::backend::windows_impl::set_wait_limits((first, later)),
    };
    #[cfg(not(windows))]
    {
        let _ = (first, later);
        LimitedWaits {}
    }
}

/// See [`limit_waits`].
pub struct LimitedWaits {
    #[cfg(windows)]
    before: (Duration, Duration),
}

impl Drop for LimitedWaits {
    fn drop(&mut self) {
        #[cfg(windows)]
        crate::backend::windows_impl::set_wait_limits(self.before);
    }
}

/// Did [`bounded`] end the wait this error reports?
pub fn is_held_up(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<HeldUp>().is_some())
}
