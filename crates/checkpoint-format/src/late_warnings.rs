//! Warnings raised after a command's primary effect has succeeded.

use std::cell::RefCell;
use std::fmt;

use crate::CheckpointError;

#[derive(Debug)]
pub enum LateWarning {
    Text(String),
    Typed(CheckpointError),
}

impl fmt::Display for LateWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(message) => f.write_str(message),
            Self::Typed(warning) => warning.fmt(f),
        }
    }
}

thread_local! {
    static LATE_WARNINGS: RefCell<Vec<LateWarning>> = const { RefCell::new(Vec::new()) };
}

/// Queue a warning for the caller on this thread.
pub fn record_late_warning(warning: LateWarning) {
    // A destructor may report a warning after this thread's queue was torn down.
    let _ = LATE_WARNINGS.try_with(|warnings| warnings.borrow_mut().push(warning));
}

/// Drain this thread's late warnings in the order they were recorded.
pub fn take_late_warnings() -> Vec<LateWarning> {
    LATE_WARNINGS.with(|warnings| std::mem::take(&mut *warnings.borrow_mut()))
}
