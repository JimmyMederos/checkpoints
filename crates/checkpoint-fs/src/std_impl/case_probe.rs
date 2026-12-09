//! Probing whether a held directory folds ASCII letter case.
//!
//! A definite answer (`Some(true)` or `Some(false)`) is returned only when
//! lookups and directory listings agree across an undisturbed probe window.
//! Any inconsistency skips to the next pure-ASCII candidate, falling back to
//! `None` (callers treat `None` as possibly folding).
//!
//! Known limit: "undisturbed" is judged from timestamps and identities, so a
//! change made entirely inside one timestamp tick, to a directory and entry
//! already stamped in that tick, is invisible. A writer that unlinks a name
//! before every flipped lookup and recreates it with the same inode number
//! afterwards can make a folding directory read as exact; a transient
//! case-flipped hard link can make an exact one read as folding (the safe
//! direction). Ordinary save patterns (atomic rename, in-place overwrite,
//! backup-rename, a single unlink and create) are caught. The exact answer is
//! only trusted on Linux xfs, zfs, overlayfs and ecryptfs, and on macOS only
//! when `fpathconf` fails; elsewhere a flag, the filesystem type or `fpathconf`
//! answers first.

use std::ffi::{OsStr, OsString};
use std::io;

use rustix::fs::AtFlags;
use rustix::io::retry_on_intr;
use unicode_normalization::UnicodeNormalization;

use super::StdDir;
use crate::backend::DirHandle;

/// Maximum number of pure-ASCII cased candidates tried per directory.
const TRIES: usize = 8;

/// Timestamp pair copied verbatim from `stat` without range conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

/// Identity and metadata-change stamp of one directory entry, observed
/// without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EntryStamp {
    device: u64,
    inode: u64,
    ctime: Timespec,
}

impl EntryStamp {
    fn same_file(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
}

/// Identity and change stamp of the directory being probed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    device: u64,
    inode: u64,
    mtime: Timespec,
    ctime: Timespec,
}

trait CaseProbeOps {
    fn dir_stamp(&mut self) -> io::Result<DirStamp>;
    fn list_entries(&mut self) -> io::Result<Vec<OsString>>;
    fn lookup(&mut self, name: &str) -> io::Result<EntryStamp>;
}

struct StdDirProbe<'a>(&'a StdDir);

#[allow(clippy::unnecessary_cast)]
fn entry_stamp(st: &rustix::fs::Stat) -> EntryStamp {
    EntryStamp {
        device: st.st_dev as u64,
        inode: st.st_ino as u64,
        ctime: Timespec {
            sec: st.st_ctime as i64,
            nsec: st.st_ctime_nsec as i64,
        },
    }
}

#[allow(clippy::unnecessary_cast)]
fn dir_stamp(st: &rustix::fs::Stat) -> DirStamp {
    DirStamp {
        device: st.st_dev as u64,
        inode: st.st_ino as u64,
        mtime: Timespec {
            sec: st.st_mtime as i64,
            nsec: st.st_mtime_nsec as i64,
        },
        ctime: Timespec {
            sec: st.st_ctime as i64,
            nsec: st.st_ctime_nsec as i64,
        },
    }
}

impl CaseProbeOps for StdDirProbe<'_> {
    fn dir_stamp(&mut self) -> io::Result<DirStamp> {
        let st = retry_on_intr(|| rustix::fs::fstat(&self.0.file)).map_err(io::Error::from)?;
        Ok(dir_stamp(&st))
    }

    fn list_entries(&mut self) -> io::Result<Vec<OsString>> {
        let entries = self.0.entries()?;
        Ok(entries.into_iter().map(|entry| entry.name).collect())
    }

    fn lookup(&mut self, name: &str) -> io::Result<EntryStamp> {
        let st = retry_on_intr(|| {
            rustix::fs::statat(&self.0.file, OsStr::new(name), AtFlags::SYMLINK_NOFOLLOW)
        })
        .map_err(io::Error::from)?;
        Ok(entry_stamp(&st))
    }
}

impl StdDir {
    /// Look up existing pure-ASCII names with their ASCII case flipped.
    ///
    /// A different inode or a miss proves exact names (`Some(false)`) only
    /// when the original entry and directory stayed unchanged across the
    /// whole check. A matching identity proves folding (`Some(true)`) only
    /// when the original stayed unchanged and the flipped spelling (and any
    /// normalization or ignorable-character equivalent) is absent from
    /// listings taken both before and after. Any inconsistency skips to the
    /// next candidate; no conclusive evidence returns `None`.
    pub(super) fn case_probe(&self) -> Option<bool> {
        probe_case(&mut StdDirProbe(self))
    }
}

/// Interpret Darwin's `fpathconf(fd, _PC_CASE_SENSITIVE)` return value.
/// `1` proves case-sensitive (`Some(true)`), `0` proves case-insensitive
/// (`Some(false)`), and `-1` (error/unsupported) or any other value is `None`.
#[cfg(any(test, target_os = "macos"))]
pub(super) fn parse_pathconf_case_sensitive(raw: i64) -> Option<bool> {
    match raw {
        1 => Some(true),
        0 => Some(false),
        _ => None,
    }
}

/// Combine Darwin's `_PC_CASE_SENSITIVE` answer with the entry probe fallback
/// for APFS and HFS+ directories.
#[cfg(any(test, target_os = "macos"))]
pub(super) fn macos_case_semantics(
    pathconf_case_sensitive: Option<bool>,
    probe: impl FnOnce() -> Option<bool>,
) -> crate::backend::NameSemantics {
    use crate::backend::NameSemantics;
    let folds_case = match pathconf_case_sensitive {
        Some(case_sensitive) => Some(!case_sensitive),
        None => probe(),
    };
    match folds_case {
        Some(false) => NameSemantics::default(),
        Some(true) => NameSemantics {
            case_insensitive: true,
            ..NameSemantics::default()
        },
        None => NameSemantics {
            may_fold_case: true,
            ..NameSemantics::default()
        },
    }
}

fn flip_ascii_case(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

fn contains_exact(entries: &[OsString], name: &str) -> bool {
    entries.iter().any(|entry| entry == name)
}

/// Whether `entries` contains an entry other than `name` that could resolve
/// to the pure-ASCII spelling `flipped`, either byte-for-byte or after
/// Unicode compatibility decomposition and stripping default-ignorable code
/// points (covering APFS default-ignorable stripping such as U+200B and
/// ZFS/APFS normalization such as U+212A KELVIN SIGN -> `K`).
fn listing_may_contain_flipped(entries: &[OsString], name: &str, flipped: &str) -> bool {
    entries.iter().any(|entry| {
        let Some(entry) = entry.to_str() else {
            return false;
        };
        if entry == name {
            return false;
        }
        if entry == flipped {
            return true;
        }
        !entry.is_ascii()
            && entry
                .nfkd()
                .filter(|&ch| !crate::apfs::default_ignorable(ch))
                .eq(flipped.chars())
    })
}

fn probe_case(ops: &mut impl CaseProbeOps) -> Option<bool> {
    let mut dir_before = ops.dir_stamp().ok()?;
    let mut before_entries = ops.list_entries().ok()?;
    let candidates: Vec<(String, String)> = before_entries
        .iter()
        .filter_map(|entry| {
            let name = entry.to_str()?;
            if !name.is_ascii() {
                return None;
            }
            let flipped = flip_ascii_case(name);
            (flipped != name).then(|| (name.to_string(), flipped))
        })
        .take(TRIES)
        .collect();
    let mut needs_refresh = false;

    for (name, flipped) in candidates {
        if needs_refresh {
            dir_before = ops.dir_stamp().ok()?;
            before_entries = ops.list_entries().ok()?;
            needs_refresh = false;
            if !contains_exact(&before_entries, &name) {
                continue;
            }
        }

        let before = match ops.lookup(&name) {
            Ok(stamp) => stamp,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                needs_refresh = true;
                continue;
            }
            Err(_) => return None,
        };

        let flipped_lookup = match ops.lookup(&flipped) {
            Ok(stamp) => Some(stamp),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };

        let after = match ops.lookup(&name) {
            Ok(stamp) => stamp,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                needs_refresh = true;
                continue;
            }
            Err(_) => return None,
        };
        if after != before {
            needs_refresh = true;
            continue;
        }

        match flipped_lookup {
            None => match ops.lookup(&flipped) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    needs_refresh = true;
                    continue;
                }
                Err(_) => return None,
            },
            Some(other) if !before.same_file(other) => match ops.lookup(&flipped) {
                Ok(other_after) if other_after == other => {}
                Ok(_) => {
                    needs_refresh = true;
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    needs_refresh = true;
                    continue;
                }
                Err(_) => return None,
            },
            Some(other) if other != before => {
                needs_refresh = true;
                continue;
            }
            Some(_) => {}
        }

        let after_entries = ops.list_entries().ok()?;
        if !contains_exact(&after_entries, &name) {
            needs_refresh = true;
            continue;
        }

        let final_stamp = match ops.lookup(&name) {
            Ok(stamp) => stamp,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                needs_refresh = true;
                continue;
            }
            Err(_) => return None,
        };
        if final_stamp != before {
            needs_refresh = true;
            continue;
        }

        let dir_after = ops.dir_stamp().ok()?;
        if dir_after != dir_before {
            needs_refresh = true;
            continue;
        }

        match flipped_lookup {
            None => return Some(false),
            Some(other) if !before.same_file(other) => return Some(false),
            Some(_) => {
                if listing_may_contain_flipped(&before_entries, &name, &flipped)
                    || listing_may_contain_flipped(&after_entries, &name, &flipped)
                {
                    continue;
                }
                return Some(true);
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "case_probe/tests.rs"]
mod tests;
