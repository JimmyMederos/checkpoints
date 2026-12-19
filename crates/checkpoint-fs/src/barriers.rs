//! How many durability barriers this process has asked for: file flushes
//! (`fsync`, `fdatasync`, `F_FULLFSYNC`, `FlushFileBuffers`), directory
//! flushes and whole-filesystem syncs (`syncfs`).
//!
//! Counted where each barrier is issued, before the call, so a failed one
//! counts too. A report subtracts two readings ([`SyncCounts::since`]) to say
//! how many barriers its own work took, which tells a slow disk from a lot of
//! barriers. The counts are process-wide: work on other threads of the same
//! process in between is counted as well.

use std::sync::atomic::{AtomicU64, Ordering};

static FILES: AtomicU64 = AtomicU64::new(0);
static DIRECTORIES: AtomicU64 = AtomicU64::new(0);
static FILESYSTEMS: AtomicU64 = AtomicU64::new(0);

/// A file's bytes (and maybe metadata) are being flushed.
pub fn file() {
    FILES.fetch_add(1, Ordering::Relaxed);
}

/// A directory (its names) is being flushed.
pub fn directory() {
    DIRECTORIES.fetch_add(1, Ordering::Relaxed);
}

/// A whole filesystem is being synced.
pub fn filesystem() {
    FILESYSTEMS.fetch_add(1, Ordering::Relaxed);
}

/// This process's soft limit on open files (`RLIMIT_NOFILE`), or `None` when
/// there is none, it cannot be read, or the system has no such limit
/// (Windows). Work that issues barriers from many threads at once sizes its
/// pool by it, so it never runs out of descriptors (EMFILE) on the way.
pub fn open_file_limit() -> Option<u64> {
    #[cfg(unix)]
    {
        rustix::process::getrlimit(rustix::process::Resource::Nofile).current
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Barriers asked for so far (or between two readings).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncCounts {
    pub files: u64,
    pub directories: u64,
    pub filesystems: u64,
}

impl SyncCounts {
    /// The barriers asked for in this process so far.
    pub fn now() -> Self {
        SyncCounts {
            files: FILES.load(Ordering::Relaxed),
            directories: DIRECTORIES.load(Ordering::Relaxed),
            filesystems: FILESYSTEMS.load(Ordering::Relaxed),
        }
    }

    /// The barriers asked for between `earlier` and this reading.
    pub fn since(self, earlier: SyncCounts) -> Self {
        SyncCounts {
            files: self.files.saturating_sub(earlier.files),
            directories: self.directories.saturating_sub(earlier.directories),
            filesystems: self.filesystems.saturating_sub(earlier.filesystems),
        }
    }

    pub fn total(&self) -> u64 {
        self.files + self.directories + self.filesystems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reading_counts_what_was_asked_after_the_earlier_one() {
        let before = SyncCounts::now();
        file();
        file();
        directory();
        filesystem();
        let after = SyncCounts::now().since(before);
        // Other tests in this process may add more, never fewer.
        assert!(after.files >= 2 && after.directories >= 1 && after.filesystems >= 1);
        assert!(after.total() >= 4);
        assert_eq!(before.since(SyncCounts::now()), SyncCounts::default());
    }
}
