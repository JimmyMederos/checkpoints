//! Rooted worktree cursor, stat checks and raw-blob comparison.

use super::workers::ScanResult;
use super::WorktreeChangeKind;
use crate::budget::Budget;
#[cfg(not(unix))]
use crate::error::ct;
#[cfg(not(unix))]
use crate::error::CannotTell;
#[cfg(any(not(unix), test))]
use crate::error::Reason;
use crate::error::{io_err, Result};
use crate::fsio::Dir;
use crate::hash::{ObjectHasher, Oid, EMPTY_BLOB};
use crate::index::IndexEntry;
use crate::objects::{MODE_EXEC, MODE_LINK};
use crate::retained::Buffer;
use checkpoint_fs::backend::{EntryKind, EntryMeta};
use std::borrow::Cow;
use std::ffi::OsStr;
use std::io::Read;

fn os(b: &[u8]) -> Result<Cow<'_, OsStr>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(Cow::Borrowed(OsStr::from_bytes(b)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(b)
            .map(|s| Cow::Borrowed(OsStr::new(s)))
            .map_err(|_| CannotTell::new(Reason::UnsupportedPath, "a non-UTF-8 path"))
    }
}

fn link_bytes(target: &std::path::Path) -> Result<&[u8]> {
    #[cfg(unix)]
    {
        name_bytes(target.as_os_str())
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        ct(
            Reason::UnsupportedPlatform,
            "symlink contents are only compared on Unix",
        )
    }
}

struct Cursor<'e, 'b> {
    root: Dir,
    chain: Buffer<'b, (&'e [u8], Dir)>,
    dead: Option<&'e [u8]>,
}

impl<'e, 'b> Cursor<'e, 'b> {
    fn new(root: Dir, budget: &'b Budget) -> Self {
        Self {
            root,
            chain: Buffer::new(budget),
            dead: None,
        }
    }

    fn cur(&self) -> &Dir {
        self.chain.last().map_or(&self.root, |c| &c.1)
    }

    fn enter(&mut self, prefix: &'e [u8]) -> Result<bool> {
        if let Some(dead) = self.dead {
            if prefix
                .strip_prefix(dead)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
            {
                return Ok(false);
            }
            self.dead = None;
        }
        let components = || prefix.split(|c| *c == b'/').filter(|name| !name.is_empty());
        let common = self
            .chain
            .iter()
            .zip(components())
            .take_while(|(held, current)| held.0 == *current)
            .count();
        while self.chain.len() > common {
            self.chain.pop();
        }
        let mut consumed = 0;
        for (i, name) in components().enumerate() {
            consumed += name.len();
            if i >= common {
                match self.cur().sub_lenient(&os(name)?)? {
                    Some(dir) => self.chain.push((name, dir))?,
                    None => {
                        self.dead = Some(&prefix[..consumed]);
                        return Ok(false);
                    }
                }
            }
            consumed += 1;
        }
        Ok(true)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Ctx<'a> {
    pub(super) filemode: bool,
    pub(super) symlinks: bool,
    pub(super) index_mtime: Option<(u32, u32)>,
    pub(super) force_hash: bool,
    pub(super) budget: &'a Budget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Clean,
    Changed(WorktreeChangeKind),
}

fn split_path(p: &[u8]) -> (&[u8], &[u8]) {
    match p.iter().rposition(|c| *c == b'/') {
        Some(at) => (&p[..at], &p[at + 1..]),
        None => (&[], p),
    }
}

fn secs_nanos(ns: i128) -> (u32, u32) {
    (
        ns.div_euclid(1_000_000_000) as i64 as u32,
        ns.rem_euclid(1_000_000_000) as u32,
    )
}

/// The cached stat of the entry still describes the file.
fn stat_matches(e: &IndexEntry, md: &EntryMeta) -> bool {
    let Some(f) = md.facts else { return false };
    if md.len as u32 != e.size {
        return false;
    }
    // git without USE_NSEC stores zero nanoseconds: then only seconds count.
    let (ms, mn) = secs_nanos(f.mtime_ns);
    if ms != e.mtime.0 || (e.mtime.1 != 0 && mn != e.mtime.1) {
        return false;
    }
    let Some(c) = f.ctime_ns else { return false };
    let (cs, cn) = secs_nanos(c);
    if cs != e.ctime.0 || (e.ctime.1 != 0 && cn != e.ctime.1) {
        return false;
    }
    match (f.inode, f.device) {
        (Some(i), Some(d)) => i as u32 == e.ino && d as u32 == e.dev,
        _ => false,
    }
}

/// The racy-timestamp rule: an entry whose mtime is not older than the index
/// file itself cannot be trusted by its stat.
pub(super) fn racy(e: &IndexEntry, index_mtime: Option<(u32, u32)>) -> bool {
    let Some((is, ins)) = index_mtime else {
        return true;
    };
    if e.mtime.0 != is {
        return e.mtime.0 > is;
    }
    e.mtime.1 == 0 || ins == 0 || e.mtime.1 >= ins
}

fn read_chunk_len(remaining: u64, buf_len: usize) -> usize {
    remaining.min(buf_len as u64) as usize
}

fn hash_file(
    dir: &Dir,
    name: &OsStr,
    rel: &[u8],
    ctx: &Ctx,
) -> Result<std::result::Result<Oid, WorktreeChangeKind>> {
    let shown = || String::from_utf8_lossy(rel).into_owned();
    let mut f = match dir.open_regular(name) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Err(WorktreeChangeKind::Deleted))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory || e.raw_os_error() == Some(40) => {
            return Ok(Err(WorktreeChangeKind::TypeChanged))
        }
        Err(e) => return Err(io_err(&e, &format!("open {}", shown()))),
    };
    let md = f
        .metadata()
        .map_err(|e| io_err(&e, &format!("fstat {}", shown())))?;
    if !md.is_file() {
        return Ok(Err(WorktreeChangeKind::TypeChanged));
    }
    let len = md.len();
    let mut h = ObjectHasher::new("blob", len);
    let mut memory = ctx.budget.output();
    let mut buf = memory.vec(128 * 1024)?;
    buf.resize(128 * 1024, 0u8);
    let mut left = len;
    while left > 0 {
        ctx.budget.tick()?;
        let want = read_chunk_len(left, buf.len());
        let n = f
            .read(&mut buf[..want])
            .map_err(|e| io_err(&e, &format!("read {}", shown())))?;
        if n == 0 {
            // Shrank while we read it: it is not what the index holds.
            return Ok(Err(WorktreeChangeKind::Modified));
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(Ok(h.finish()?))
}

fn check_entry<'e>(cur: &mut Cursor<'e, '_>, e: &'e IndexEntry, ctx: &Ctx) -> Result<Outcome> {
    use WorktreeChangeKind as K;
    let (dirs, name) = split_path(&e.path);
    if !cur.enter(dirs)? {
        return Ok(Outcome::Changed(K::Deleted));
    }
    let osname = os(name)?;
    let shown = || String::from_utf8_lossy(&e.path).into_owned();
    let md = match cur.cur().lstat(&osname) {
        Ok(m) => m,
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.kind() == std::io::ErrorKind::NotADirectory =>
        {
            return Ok(Outcome::Changed(K::Deleted))
        }
        Err(err) => return Err(io_err(&err, &format!("stat {}", shown()))),
    };
    let is_link_entry = e.mode == MODE_LINK;
    match (md.kind, is_link_entry) {
        (EntryKind::Symlink, true) | (EntryKind::File, false) => {}
        (EntryKind::File, true) if !ctx.symlinks => {}
        // git calls a directory where a file was "deleted" (the file is gone).
        (EntryKind::Dir, _) => return Ok(Outcome::Changed(K::Deleted)),
        _ => return Ok(Outcome::Changed(K::TypeChanged)),
    }
    let mut mode_changed = false;
    if ctx.filemode && !is_link_entry {
        if let Some(m) = md.mode {
            mode_changed = (m & 0o100 != 0) != (e.mode == MODE_EXEC);
        }
    }
    let settle = |same: bool| {
        if !same {
            Outcome::Changed(K::Modified)
        } else if mode_changed {
            Outcome::Changed(K::ModeChanged)
        } else {
            Outcome::Clean
        }
    };
    if !ctx.force_hash {
        if stat_matches(e, &md) && !racy(e, ctx.index_mtime) {
            return Ok(settle(true));
        }
        if md.kind == EntryKind::File && md.len == 0 && e.oid == EMPTY_BLOB {
            return Ok(settle(true));
        }
    }
    if md.kind == EntryKind::Symlink {
        let target = match cur.cur().read_link(&osname) {
            Ok(t) => t,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Outcome::Changed(K::Deleted))
            }
            Err(err) => return Err(io_err(&err, &format!("readlink {}", shown()))),
        };
        // The backend-returned PathBuf is a backend temporary; borrow its bytes
        // directly rather than allocating an additional reader-owned copy.
        let target = link_bytes(&target)?;
        let mut h = ObjectHasher::new("blob", target.len() as u64);
        h.update(target);
        return Ok(settle(h.finish()? == e.oid));
    }
    match hash_file(cur.cur(), &osname, &e.path, ctx)? {
        Ok(oid) => Ok(settle(oid == e.oid)),
        Err(kind) => Ok(Outcome::Changed(kind)),
    }
}

pub(super) fn scan_chunk(
    root: Dir,
    base: usize,
    entries: &[&IndexEntry],
    ctx: &Ctx<'_>,
) -> ScanResult {
    let b = ctx.budget;
    let mut cur = Cursor::new(root, b);
    let mut out = Buffer::new(b);
    for (i, e) in entries.iter().enumerate() {
        if i % 256 == 0 {
            b.tick()?;
        }
        if let Outcome::Changed(k) = check_entry(&mut cur, e, ctx)? {
            out.push((base + i, k))?;
        }
    }
    Ok(out.finish())
}

pub(super) fn name_bytes(n: &OsStr) -> Result<&[u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(n.as_bytes())
    }
    #[cfg(not(unix))]
    {
        n.to_str()
            .map(str::as_bytes)
            .ok_or_else(|| CannotTell::new(Reason::UnsupportedPath, "a non-UTF-8 name"))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/status_cursor.rs"]
mod cursor_tests;
