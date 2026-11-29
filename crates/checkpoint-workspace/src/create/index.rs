//! Writing the new worktree's git index from what is already known.
//!
//! The index git would make after a checkout holds, per path, the blob id,
//! the mode and the `lstat` of the file it just wrote. `ws new` knows the
//! blob ids (it read the commit's tree) and has just written every file, so
//! it writes the same index itself: version 2, entries sorted by path, no
//! extensions, the SHA-1 trailer. No file is read or hashed again and no
//! repository program (filter, hook) runs; `git status` right after finds
//! every stat matching and has nothing to look at.
//!
//! The stat of each file is taken while the tree is still in its private
//! staging container (mode 0700), with `fstat` on the very descriptor its
//! bytes were written through, after its last change (the mode is set and
//! the mtime pinned before), so the entry describes the inode that holds
//! the hashed bytes exactly as placed (a link's is an `lstat`). A later
//! write to the file changes its ctime and mtime and git sees it (HAZARDS
//! H146).

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};

/// The stat fields git keeps, truncated to 32 bits as git does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EntryStat {
    pub ctime_s: u32,
    pub ctime_ns: u32,
    pub mtime_s: u32,
    pub mtime_ns: u32,
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

/// One stage-0 index entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub path: Vec<u8>,
    /// The index mode: `0o100644`, `0o100755`, `0o120000` or `0o160000`.
    pub mode: u32,
    pub oid: [u8; 20],
    pub stat: EntryStat,
}

#[cfg(unix)]
impl EntryStat {
    /// From an `lstat` (git's `fill_stat_data`).
    pub fn of(meta: &std::fs::Metadata) -> EntryStat {
        use std::os::unix::fs::MetadataExt;
        EntryStat {
            ctime_s: meta.ctime() as u32,
            ctime_ns: meta.ctime_nsec() as u32,
            mtime_s: meta.mtime() as u32,
            mtime_ns: meta.mtime_nsec() as u32,
            dev: meta.dev() as u32,
            ino: meta.ino() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            size: meta.size() as u32,
        }
    }
}

/// The bytes of an index (version 2) holding `entries`, which must be
/// sorted by path bytes with no duplicates (refused otherwise, never fixed
/// up: a caller with unsorted rows has a bug).
pub fn encode(entries: &[IndexEntry]) -> Result<Vec<u8>, CheckpointError> {
    let mut out = Vec::with_capacity(12 + entries.len() * 100 + 20);
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&2u32.to_be_bytes());
    let count = u32::try_from(entries.len()).map_err(|_| bad("too many entries"))?;
    out.extend_from_slice(&count.to_be_bytes());
    let mut previous: Option<&[u8]> = None;
    for entry in entries {
        if let Some(prev) = previous {
            if prev >= entry.path.as_slice() {
                return Err(bad("entries are not sorted by path"));
            }
        }
        previous = Some(&entry.path);
        if entry.path.is_empty() || entry.path.contains(&0) {
            return Err(bad("an empty path or a path with a NUL"));
        }
        if !matches!(entry.mode, 0o100644 | 0o100755 | 0o120000 | 0o160000) {
            return Err(bad("a mode git does not record"));
        }
        let start = out.len();
        let s = &entry.stat;
        for field in [
            s.ctime_s, s.ctime_ns, s.mtime_s, s.mtime_ns, s.dev, s.ino, entry.mode, s.uid, s.gid,
            s.size,
        ] {
            out.extend_from_slice(&field.to_be_bytes());
        }
        out.extend_from_slice(&entry.oid);
        // Flags: no assume-valid, no extended flags, stage 0, the name
        // length (0xFFF when it does not fit).
        let flags = entry.path.len().min(0xFFF) as u16;
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&entry.path);
        // NUL padding to a multiple of 8, at least one NUL.
        let len = out.len() - start;
        let padded = (len + 8) & !7;
        out.resize(start + padded, 0);
    }
    let digest = checkpoint_gitread::sha1(&out).map_err(|e| {
        bad(&format!(
            "the index checksum could not be computed: {}",
            e.detail
        ))
    })?;
    out.extend_from_slice(&digest);
    Ok(out)
}

fn bad(why: &str) -> CheckpointError {
    refusal(
        "ws/new-index",
        format!("the new worktree's index could not be built: {why}"),
        JsonObject::from([("why", JsonValue::from(why))]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, mode: u32) -> IndexEntry {
        IndexEntry {
            path: path.as_bytes().to_vec(),
            mode,
            oid: [7; 20],
            stat: EntryStat {
                size: 3,
                ..EntryStat::default()
            },
        }
    }

    #[test]
    fn layout_matches_git() {
        let bytes = encode(&[entry("a", 0o100644), entry("bc/d", 0o100755)]).unwrap();
        assert_eq!(&bytes[..4], b"DIRC");
        assert_eq!(&bytes[4..12], &[0, 0, 0, 2, 0, 0, 0, 2]);
        // 62 fixed bytes + "a" + padding to 64.
        let first = &bytes[12..12 + 64];
        assert_eq!(&first[24..28], &0o100644u32.to_be_bytes());
        assert_eq!(&first[60..62], &1u16.to_be_bytes());
        assert_eq!(first[62], b'a');
        assert_eq!(first[63], 0);
        // 62 + 4 = 66 -> 72.
        assert_eq!(bytes.len(), 12 + 64 + 72 + 20);
        let digest = checkpoint_gitread::sha1(&bytes[..bytes.len() - 20]).unwrap();
        assert_eq!(&bytes[bytes.len() - 20..], &digest);
    }

    #[test]
    fn exact_multiple_of_eight_still_gets_a_nul() {
        // 62 + 2 = 64: git pads with a full 8 NULs.
        let bytes = encode(&[entry("ab", 0o100644)]).unwrap();
        assert_eq!(bytes.len(), 12 + 72 + 20);
    }

    #[test]
    fn unsorted_or_odd_entries_refuse() {
        assert!(encode(&[entry("b", 0o100644), entry("a", 0o100644)]).is_err());
        assert!(encode(&[entry("a", 0o100644), entry("a", 0o100644)]).is_err());
        assert!(encode(&[entry("a", 0o100664)]).is_err());
    }
}
