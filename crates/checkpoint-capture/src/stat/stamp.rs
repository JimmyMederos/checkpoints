//! Platform stat observations and compact timestamp representation.

use std::fs::Metadata;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How much older than an observation a file's newest timestamp must be before
/// an equal stamp may be taken for "not written since": filesystem timestamps
/// have coarse ticks, and a write inside the same tick does not move them.
pub const RACY_MARGIN: Duration = Duration::from_secs(2);

/// Wall clock as signed nanoseconds since the Unix epoch.
pub fn now_ns() -> i128 {
    system_time_ns(SystemTime::now())
}

fn system_time_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    }
}

/// Everything a stat observation says about one regular file. Equality of
/// the whole tuple does not prove content equality.
///
/// The walk keeps one of these per file of the tree, so it is stored
/// compactly (56 bytes, not 128): timestamps as `i64` nanoseconds since the
/// Unix epoch (years 1677 to 2262; a time outside that range yields NO
/// stamp, never a wrong match), and the optional
/// fields as a flag byte beside zeroed values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatStamp {
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    birth_ns: i64,
    inode: u64,
    device: u64,
    mode: u32,
    /// Which optional fields are present: see the `HAS_*` bits.
    present: u8,
}

const HAS_CTIME: u8 = 1;
const HAS_BIRTH: u8 = 1 << 1;
const HAS_INODE: u8 = 1 << 2;
const HAS_DEVICE: u8 = 1 << 3;
const HAS_MODE: u8 = 1 << 4;

fn narrow(ns: i128) -> Option<i64> {
    i64::try_from(ns).ok()
}

impl StatStamp {
    /// The stamp of an observed file, or `None` when the platform cannot
    /// give a modification time.
    pub fn of(meta: &Metadata) -> Option<StatStamp> {
        let mtime_ns = system_time_ns(meta.modified().ok()?);
        let birth_ns = meta.created().ok().map(system_time_ns);
        #[cfg(unix)]
        let (ctime_ns, inode, device, mode) = {
            use std::os::unix::fs::MetadataExt;
            (
                Some(i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())),
                Some(meta.ino()),
                Some(meta.dev()),
                Some(meta.mode()),
            )
        };
        #[cfg(not(unix))]
        let (ctime_ns, inode, device, mode) = (None, None, None, None);
        StatStamp::assemble(
            meta.len(),
            mtime_ns,
            ctime_ns,
            birth_ns,
            inode,
            device,
            mode,
        )
    }

    /// The stamp of a regular file from the facts a rooted `lstat` reported
    /// (the walk's own stat): the very tuple [`StatStamp::of`] would read
    /// from a second stat of the same file, without making one.
    /// An inode number that does not fit the stamp's 64 bits (a 128-bit
    /// Windows file id) yields no stamp, never a wrong match.
    pub fn from_facts(size: u64, facts: &checkpoint_fs::StatFacts) -> Option<StatStamp> {
        let inode = match facts.inode {
            Some(inode) => Some(u64::try_from(inode).ok()?),
            None => None,
        };
        StatStamp::assemble(
            size,
            facts.mtime_ns,
            facts.ctime_ns,
            facts.birth_ns,
            inode,
            facts.device,
            facts.st_mode,
        )
    }

    fn assemble(
        size: u64,
        mtime_ns: i128,
        ctime_ns: Option<i128>,
        birth_ns: Option<i128>,
        inode: Option<u64>,
        device: Option<u64>,
        mode: Option<u32>,
    ) -> Option<StatStamp> {
        // A time that does not fit is unrepresentable here: no stamp.
        let ctime = ctime_ns.map(narrow);
        let birth = birth_ns.map(narrow);
        if matches!(ctime, Some(None)) || matches!(birth, Some(None)) {
            return None;
        }
        let mut present = 0;
        for (has, bit) in [
            (ctime.is_some(), HAS_CTIME),
            (birth.is_some(), HAS_BIRTH),
            (inode.is_some(), HAS_INODE),
            (device.is_some(), HAS_DEVICE),
            (mode.is_some(), HAS_MODE),
        ] {
            if has {
                present |= bit;
            }
        }
        Some(StatStamp {
            size,
            mtime_ns: narrow(mtime_ns)?,
            ctime_ns: ctime.flatten().unwrap_or(0),
            birth_ns: birth.flatten().unwrap_or(0),
            inode: inode.unwrap_or(0),
            device: device.unwrap_or(0),
            mode: mode.unwrap_or(0),
            present,
        })
    }

    /// The file's length in this observation.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The modification time, nanoseconds since the Unix epoch.
    pub fn mtime_ns(&self) -> i128 {
        i128::from(self.mtime_ns)
    }

    /// Is `other` this same observation apart from the change time? A change
    /// time moves for reasons that leave the content alone (another name of a
    /// hard link unlinked, a chmod, a chown); the other fields (size,
    /// modification time, inode, birth time, device, mode) may move when the
    /// file is written or replaced. Equality of the rest is NOT proof the
    /// content is the same (a write inside one timestamp tick keeps them), so
    /// a caller that acts on it re-reads the content.
    pub fn same_apart_from_ctime(&self, other: &StatStamp) -> bool {
        StatStamp {
            ctime_ns: other.ctime_ns,
            present: self.present,
            ..*self
        } == *other
            && self.present == other.present
    }

    /// The newest timestamp in the tuple (the later of modification and
    /// change time): what the racy rule compares.
    pub fn newest_ns(&self) -> i128 {
        let ctime = if self.present & HAS_CTIME != 0 {
            i128::from(self.ctime_ns)
        } else {
            i128::MIN
        };
        i128::from(self.mtime_ns).max(ctime)
    }
}
