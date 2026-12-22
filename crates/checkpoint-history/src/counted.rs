//! Counts what this thread reads from a store, so that a test can pin a cost
//! by the reads it takes and not by a clock.

use std::cell::Cell;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Reads {
    pub(crate) records: usize,
    pub(crate) manifests: usize,
    pub(crate) sizes: usize,
}

pub(crate) enum Read {
    Record,
    Manifest,
    Size,
}

thread_local! {
    static READS: Cell<Reads> = const {
        Cell::new(Reads {
            records: 0,
            manifests: 0,
            sizes: 0,
        })
    };
}

pub(crate) fn note(read: Read) {
    let mut reads = READS.get();
    match read {
        Read::Record => reads.records += 1,
        Read::Manifest => reads.manifests += 1,
        Read::Size => reads.sizes += 1,
    }
    READS.set(reads);
}

/// Run `f` and return what it read.
pub(crate) fn during<T>(f: impl FnOnce() -> T) -> (T, Reads) {
    READS.set(Reads::default());
    let value = f();
    (value, READS.get())
}
