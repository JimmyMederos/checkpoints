//! The index (`.git/index`), versions 2, 3 and 4.
//!
//! The trailing checksum is verified before anything is parsed. Required
//! extensions we do not implement (`link`: split index, `sdir`: sparse index)
//! are named refusals. Optional extensions (`TREE`, `REUC`, `UNTR`, `FSMN`,
//! `EOIE`, `IEOT`) are derived data and are skipped; in particular the
//! untracked cache and the fsmonitor bitmap are never trusted.

use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::hash::{sha1, Oid};
use crate::objects::{MODE_DIR, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
use crate::retained::{Output, Retained};

/// One index entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub path: Vec<u8>,
    /// 0 for a normal entry; 1, 2, 3 for the sides of a merge conflict.
    pub stage: u8,
    /// `0o100644`, `0o100755`, `0o120000` or `0o160000` (gitlink).
    pub mode: u32,
    pub oid: Oid,
    /// The cached file size (the low 32 bits, as git stores it).
    pub size: u32,
    /// Cached change time: seconds, nanoseconds.
    pub ctime: (u32, u32),
    /// Cached modification time: seconds, nanoseconds.
    pub mtime: (u32, u32),
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    /// `git update-index --assume-unchanged`.
    pub assume_unchanged: bool,
    /// `git update-index --skip-worktree` (sparse checkout).
    pub skip_worktree: bool,
    /// `git add -N`.
    pub intent_to_add: bool,
}

/// A parsed, checksum-verified index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub version: u32,
    /// Sorted by path (bytes), then stage.
    pub entries: Vec<IndexEntry>,
    /// The index file's own modification time (seconds, nanoseconds), the
    /// reference of the racy-timestamp rule. `None` when it could not be
    /// read, which makes every entry racy.
    pub file_mtime: Option<(u32, u32)>,
}

impl Index {
    pub fn has_conflicts(&self) -> bool {
        self.entries.iter().any(|e| e.stage != 0)
    }
}

fn bad(why: impl AsRef<str>) -> CannotTell {
    CannotTell::new(Reason::CorruptIndex, why)
}

/// Admit the requested vector payload before entering the allocator. Retain
/// the existing conservative entry estimate when it exceeds that payload.
/// These output charges last for the rest of the call, including on errors.
fn index_vec_with<T>(
    count: usize,
    minimum_charge: u64,
    output: &mut Output,
    allocate: impl FnOnce(usize) -> Result<Vec<T>>,
) -> Result<Vec<T>> {
    let layout = std::alloc::Layout::array::<T>(count).map_err(|_| {
        CannotTell::new(
            Reason::BudgetSize,
            "index allocation size is not representable",
        )
    })?;
    let payload = u64::try_from(layout.size()).map_err(|_| {
        CannotTell::new(
            Reason::BudgetSize,
            "index allocation size is not representable",
        )
    })?;
    output.admit(minimum_charge.max(payload))?;
    allocate(count)
}

fn index_vec<T>(count: usize, minimum_charge: u64, output: &mut Output) -> Result<Vec<T>> {
    index_vec_with(count, minimum_charge, output, |count| {
        let mut out = Vec::new();
        out.try_reserve_exact(count)
            .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate index output"))?;
        Ok(out)
    })
}

fn reconstructed_path_len(keep: usize, suffix: usize) -> Result<usize> {
    keep.checked_add(suffix)
        .ok_or_else(|| CannotTell::new(Reason::BudgetSize, "index path size is not representable"))
}

/// Components git itself would never put in the index.
pub(crate) fn validate_path(p: &[u8]) -> Result<()> {
    if p.is_empty() {
        return ct(Reason::UnsupportedPath, "an empty index path");
    }
    for comp in p.split(|c| *c == b'/') {
        if comp.is_empty()
            || comp == b"."
            || comp == b".."
            || comp.eq_ignore_ascii_case(b".git")
            || (cfg!(windows) && comp.contains(&b'\\'))
        {
            return ct(
                Reason::UnsupportedPath,
                format!(
                    "the index path {:?} has a component we refuse",
                    String::from_utf8_lossy(p)
                ),
            );
        }
    }
    Ok(())
}

struct R<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .i
            .checked_add(n)
            .ok_or_else(|| bad("offset overflow"))?;
        let s = self
            .b
            .get(self.i..end)
            .ok_or_else(|| bad("truncated entry"))?;
        self.i = end;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32> {
        let s = self.take(4)?;
        Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn u16(&mut self) -> Result<u16> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
}

/// Parse an index file's bytes.
pub(crate) fn parse_index(
    buf: &[u8],
    file_mtime: Option<(u32, u32)>,
    budget: &Budget,
) -> Result<Retained<Index>> {
    let mut output = budget.output();
    if buf.len() < 12 + 20 {
        return Err(bad("shorter than a header and a checksum"));
    }
    if &buf[..4] != b"DIRC" {
        return Err(bad("no DIRC signature"));
    }
    let (body, trailer) = buf.split_at(buf.len() - 20);
    if sha1(body)?[..] != *trailer {
        return Err(bad("the checksum does not match the content"));
    }
    let mut r = R { b: body, i: 4 };
    let version = r.u32()?;
    if !(2..=4).contains(&version) {
        return ct(Reason::UnsupportedIndex, format!("index version {version}"));
    }
    let count = r.u32()? as usize;
    if count as u64 > budget.limits.max_index_entries {
        return ct(Reason::BudgetCount, format!("{count} index entries"));
    }
    if count.saturating_mul(64) > body.len() {
        return Err(bad("more entries declared than the file can hold"));
    }
    let entry_charge = (count as u64).checked_mul(160).ok_or_else(|| {
        CannotTell::new(
            Reason::BudgetSize,
            "index entry charge is not representable",
        )
    })?;
    let mut entries: Vec<IndexEntry> = index_vec(count, entry_charge, &mut output)?;
    let mut deferred: Option<CannotTell> = None;
    for _ in 0..count {
        if entries.len().is_multiple_of(512) {
            budget.tick()?;
        }
        let start = r.i;
        let ctime = (r.u32()?, r.u32()?);
        let mtime = (r.u32()?, r.u32()?);
        let dev = r.u32()?;
        let ino = r.u32()?;
        let mode = r.u32()?;
        let uid = r.u32()?;
        let gid = r.u32()?;
        let size = r.u32()?;
        let oid = Oid(<[u8; 20]>::try_from(r.take(20)?).map_err(|_| bad("oid"))?);
        let flags = r.u16()?;
        let assume_unchanged = flags & 0x8000 != 0;
        let stage = ((flags >> 12) & 3) as u8;
        let (mut skip_worktree, mut intent_to_add) = (false, false);
        if flags & 0x4000 != 0 {
            if version < 3 {
                return Err(bad("an extended flag in a version 2 index"));
            }
            let x = r.u16()?;
            skip_worktree = x & 0x4000 != 0;
            intent_to_add = x & 0x2000 != 0;
            if x & !0x6000 != 0 {
                return ct(
                    Reason::UnsupportedIndex,
                    format!("unknown extended flags {x:#06x}"),
                );
            }
        }
        match mode {
            MODE_FILE | MODE_EXEC | MODE_LINK | MODE_GITLINK => {}
            MODE_DIR => {
                return ct(Reason::SparseIndex, "a directory entry in the index");
            }
            _ => return Err(bad(format!("entry mode {mode:o}"))),
        }
        let path: Vec<u8> = if version == 4 {
            // The previous entry already owns this path; a second copy would
            // be an unnecessary, separately live reconstruction allocation.
            let prev_path = entries.last().map_or(&[][..], |e| e.path.as_slice());
            let mut c = r.u8()?;
            let mut n = u64::from(c & 127);
            while c & 128 != 0 {
                c = r.u8()?;
                n = n
                    .checked_add(1)
                    .and_then(|v| v.checked_mul(128))
                    .map(|v| v + u64::from(c & 127))
                    .ok_or_else(|| bad("prefix length overflow"))?;
            }
            let n = usize::try_from(n).map_err(|_| bad("prefix length"))?;
            let keep = prev_path
                .len()
                .checked_sub(n)
                .ok_or_else(|| bad("a prefix longer than the previous path"))?;
            let rest = &body[r.i.min(body.len())..];
            let nul = rest
                .iter()
                .position(|b| *b == 0)
                .ok_or_else(|| bad("an unterminated path"))?;
            let mut p = index_vec(reconstructed_path_len(keep, nul)?, 0, &mut output)?;
            p.extend_from_slice(&prev_path[..keep]);
            p.extend_from_slice(&rest[..nul]);
            r.i += nul + 1;
            p
        } else {
            let rest = &body[r.i.min(body.len())..];
            let nul = rest
                .iter()
                .position(|b| *b == 0)
                .ok_or_else(|| bad("an unterminated path"))?;
            let mut p = index_vec(nul, 0, &mut output)?;
            p.extend_from_slice(&rest[..nul]);
            // Padded with NULs to a multiple of 8 (at least one).
            let total = (r.i - start + nul + 8) / 8 * 8;
            let end = start + total;
            let pad = body
                .get(r.i + nul..end)
                .ok_or_else(|| bad("truncated padding"))?;
            if pad.iter().any(|b| *b != 0) {
                return Err(bad("non-zero padding"));
            }
            r.i = end;
            p
        };
        // `flags & 0xfff` is the name length when it fits (0xfff otherwise):
        // git refuses an entry where it disagrees with the name.
        let field = (flags & 0xfff) as usize;
        if field != 0xfff && field != path.len() && deferred.is_none() {
            deferred = Some(bad("the name length field does not match the name"));
        }
        // Path and order problems are remembered, not returned yet: a split
        // or sparse index has placeholder entries, and the extension that
        // names it is the better refusal.
        if deferred.is_none() {
            if let Err(e) = validate_path(&path) {
                deferred = Some(e);
            } else if let Some(prev) = entries.last() {
                let ord = prev.path.cmp(&path).then(prev.stage.cmp(&stage));
                if ord != std::cmp::Ordering::Less {
                    deferred = Some(bad("entries out of order or duplicated"));
                }
            }
        }
        entries.push(IndexEntry {
            path,
            stage,
            mode,
            oid,
            size,
            ctime,
            mtime,
            dev,
            ino,
            uid,
            gid,
            assume_unchanged,
            skip_worktree,
            intent_to_add,
        });
    }
    // Extensions: 4-byte signature, 4-byte length.
    while r.i < body.len() {
        if body.len() - r.i < 8 {
            return Err(bad("trailing bytes after the entries"));
        }
        let sig = r.take(4)?;
        let len = r.u32()? as usize;
        let _payload = r.take(len)?;
        if !sig[0].is_ascii_uppercase() {
            // A lowercase first letter marks an extension a reader must
            // understand to read the index correctly.
            return match sig {
                b"link" => ct(Reason::SplitIndex, "a split index (link extension)"),
                b"sdir" => ct(Reason::SparseIndex, "a sparse index (sdir extension)"),
                _ => ct(
                    Reason::UnsupportedIndex,
                    format!("required extension {:?}", String::from_utf8_lossy(sig)),
                ),
            };
        }
    }
    if let Some(e) = deferred {
        return Err(e);
    }
    Ok(output.finish(Index {
        version,
        entries,
        file_mtime,
    }))
}

#[cfg(test)]
#[path = "../tests/unit/index_allocation.rs"]
mod allocation_tests;

#[cfg(test)]
pub(crate) mod build {
    //! A tiny index writer for tests (versions 2 and 3), so parser tests do
    //! not need git.
    use super::*;

    pub fn entry(path: &str, fill: u8) -> IndexEntry {
        IndexEntry {
            path: path.as_bytes().to_vec(),
            stage: 0,
            mode: MODE_FILE,
            oid: Oid([fill; 20]),
            size: 3,
            ctime: (1, 2),
            mtime: (3, 4),
            dev: 5,
            ino: 6,
            uid: 7,
            gid: 8,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        }
    }

    pub fn write(version: u32, entries: &[IndexEntry], ext: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut b = b"DIRC".to_vec();
        b.extend(version.to_be_bytes());
        b.extend((entries.len() as u32).to_be_bytes());
        let mut prev: Vec<u8> = Vec::new();
        for e in entries {
            let start = b.len();
            for v in [
                e.ctime.0, e.ctime.1, e.mtime.0, e.mtime.1, e.dev, e.ino, e.mode, e.uid, e.gid,
                e.size,
            ] {
                b.extend(v.to_be_bytes());
            }
            b.extend(e.oid.0);
            let extended = e.skip_worktree || e.intent_to_add;
            let mut flags = (u16::from(e.stage) << 12) | e.path.len().min(0xfff) as u16;
            if e.assume_unchanged {
                flags |= 0x8000;
            }
            if extended {
                flags |= 0x4000;
            }
            b.extend(flags.to_be_bytes());
            if extended {
                let mut x = 0u16;
                if e.skip_worktree {
                    x |= 0x4000;
                }
                if e.intent_to_add {
                    x |= 0x2000;
                }
                b.extend(x.to_be_bytes());
            }
            if version == 4 {
                let common = prev.iter().zip(&e.path).take_while(|(a, b)| a == b).count();
                let strip = prev.len() - common;
                // offset-encoded varint of `strip`
                let mut tmp = vec![(strip & 127) as u8];
                let mut s = strip >> 7;
                while s > 0 {
                    s -= 1;
                    tmp.push(0x80 | (s & 127) as u8);
                    s >>= 7;
                }
                tmp.reverse();
                b.extend(tmp);
                b.extend(&e.path[common..]);
                b.push(0);
                prev = e.path.clone();
            } else {
                b.extend(&e.path);
                b.push(0);
                while !(b.len() - start).is_multiple_of(8) {
                    b.push(0);
                }
            }
        }
        for (sig, payload) in ext {
            b.extend(sig.iter());
            b.extend((payload.len() as u32).to_be_bytes());
            b.extend(payload);
        }
        let sum = sha1(&b).unwrap();
        b.extend(sum);
        b
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;
    use crate::budget::Limits;

    fn bud() -> Budget {
        Budget::new(&Limits::default())
    }

    fn sample() -> Vec<IndexEntry> {
        let mut v = vec![
            entry("a.txt", 1),
            entry("dir/b", 2),
            entry("dir/b2", 3),
            entry("dir/sub/c", 4),
            entry("z", 5),
        ];
        v[1].skip_worktree = true;
        v[2].intent_to_add = true;
        v[3].assume_unchanged = true;
        v
    }

    #[test]
    fn round_trips_in_every_version() {
        for ver in [3, 4] {
            let es = sample();
            let b = write(ver, &es, &[(b"TREE", vec![1, 2, 3])]);
            let ix = parse_index(&b, None, &bud()).unwrap();
            assert_eq!(ix.entries, es, "version {ver}");
        }
        let plain = vec![entry("a", 1), entry("b/c", 2)];
        let ix = parse_index(&write(2, &plain, &[]), None, &bud()).unwrap();
        assert_eq!(ix.entries, plain);
    }

    #[test]
    fn checksum_and_truncation() {
        let b = write(3, &sample(), &[]);
        for n in [0, 5, 12, 31, b.len() - 1, b.len() / 2] {
            assert!(parse_index(&b[..n], None, &bud()).is_err(), "cut at {n}");
        }
        for at in [4, 9, 20, 40, b.len() - 25] {
            let mut x = b.clone();
            x[at] ^= 0x10;
            assert!(parse_index(&x, None, &bud()).is_err(), "flip at {at}");
        }
    }

    #[test]
    fn refusals() {
        let mk = |v, es: &[IndexEntry], ext: &[(&[u8; 4], Vec<u8>)]| write(v, es, ext);
        let e = parse_index(&mk(3, &sample(), &[(b"link", vec![0; 4])]), None, &bud());
        assert_eq!(e.unwrap_err().reason, Reason::SplitIndex);
        let e = parse_index(&mk(3, &sample(), &[(b"sdir", vec![])]), None, &bud());
        assert_eq!(e.unwrap_err().reason, Reason::SparseIndex);
        let e = parse_index(&mk(3, &sample(), &[(b"zzzz", vec![])]), None, &bud());
        assert_eq!(e.unwrap_err().reason, Reason::UnsupportedIndex);
        let e = parse_index(&mk(5, &sample(), &[]), None, &bud());
        assert_eq!(e.unwrap_err().reason, Reason::UnsupportedIndex);
        let mut dir = entry("d", 1);
        dir.mode = MODE_DIR;
        let e = parse_index(&mk(3, &[dir], &[]), None, &bud());
        assert_eq!(e.unwrap_err().reason, Reason::SparseIndex);
        for p in ["../x", "a//b", ".git/x", "a/.GIT", "a/./b", "/abs"] {
            let e = parse_index(&mk(3, &[entry(p, 1)], &[]), None, &bud());
            assert!(e.is_err(), "{p}");
        }
        // out of order
        let e = parse_index(&mk(3, &[entry("b", 1), entry("a", 2)], &[]), None, &bud());
        assert!(e.is_err());
        // unknown extended flag bit
        let mut x = entry("a", 1);
        x.skip_worktree = true;
        let mut b = write(3, &[x], &[]);
        let at = 12 + 62 + 1;
        b[at] |= 0x01;
        let n = b.len() - 20;
        let sum = sha1(&b[..n]).unwrap();
        b[n..].copy_from_slice(&sum);
        assert_eq!(
            parse_index(&b, None, &bud()).unwrap_err().reason,
            Reason::UnsupportedIndex
        );
    }

    #[test]
    fn conflict_stages() {
        let mut a = entry("f", 1);
        a.stage = 1;
        let mut b = entry("f", 2);
        b.stage = 2;
        let mut c = entry("f", 3);
        c.stage = 3;
        let ix = parse_index(&write(2, &[a, b, c], &[]), None, &bud()).unwrap();
        assert!(ix.has_conflicts());
        assert_eq!(ix.entries.len(), 3);
    }
}
