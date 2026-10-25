//! HEAD versus index, index versus work tree, untracked files.
//!
//! Index versus work tree is: lstat the entry (no-follow, through a held
//! directory handle), compare the stat fields the index cached, apply the
//! racy-timestamp rule, and when the stat cannot vouch for the file hash its
//! RAW bytes as a git blob and compare with the index's id.
//!
//! **No filter and no end-of-line conversion is ever applied** (`autocrlf`,
//! `eol`, `.gitattributes`, `filter.*` are all ignored; none can run). A file
//! git would call clean only after converting it, and whose stat is stale,
//! therefore reads as modified here. That is the safe direction: a caller that
//! protects work treats "modified" as "keep".

use std::borrow::Cow;
use std::ffi::OsStr;
use std::io::Read;

use checkpoint_fs::backend::{EntryKind, EntryMeta};

use crate::budget::Budget;
#[cfg(test)]
use crate::budget::Reservation;
#[cfg(not(unix))]
use crate::error::CannotTell;
use crate::error::{ct, io_err, Reason, Result};
use crate::fsio::Dir;
use crate::hash::{ObjectHasher, Oid, EMPTY_BLOB};
use crate::index::{parse_index, Index, IndexEntry};
use crate::objects::{parse_commit, walk_tree, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
#[cfg(test)]
use crate::objects::{TreeFile, MAX_PATH, MAX_TREE_DEPTH};
use crate::odb::Kind;
use crate::repo::GitRepo;
use crate::retained::{Buffer, Charged, Retained};

mod streamed;

/// How a path differs between HEAD and the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    TypeChanged,
}

/// One staged change (HEAD against the index).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedChange {
    /// Raw path bytes (git paths are not necessarily UTF-8).
    pub path: Vec<u8>,
    pub kind: ChangeKind,
}

/// Staged changes and unmerged paths, in path-byte order.
/// Repository methods return this pair in a shared immutable [`Retained`] owner.
pub type StagedChanges = (Vec<StagedChange>, Vec<Vec<u8>>);

/// How the work tree differs from the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeChangeKind {
    /// Content differs (raw bytes, see the module docs).
    Modified,
    /// The path is gone.
    Deleted,
    /// A file where a link was, a directory where a file was, ...
    TypeChanged,
    /// Same content, the executable bit differs (only with `core.filemode`).
    ModeChanged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChange {
    pub path: Vec<u8>,
    pub kind: WorktreeChangeKind,
}

/// What to compute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StatusOptions {
    /// List files that are not in the index (no ignore rules: informational).
    pub untracked: bool,
}

/// The answer of [`GitRepo::status`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// HEAD against the index (stage-0 entries).
    pub staged: Vec<StagedChange>,
    /// Paths with merge-conflict stages.
    pub unmerged: Vec<Vec<u8>>,
    /// The index against the work tree.
    pub worktree: Vec<WorktreeChange>,
    /// `git add -N` entries.
    pub intent_to_add: Vec<Vec<u8>>,
    /// Paths whose work-tree state is not examined (skip-worktree or
    /// assume-unchanged).
    pub hidden: Vec<Vec<u8>>,
    /// Gitlink (submodule) paths; what is inside them is NOT examined.
    pub gitlinks: Vec<Vec<u8>>,
    /// Files not in the index, when requested.
    pub untracked: Option<Vec<Vec<u8>>>,
    /// Number of index entries (`git ls-files | wc -l`).
    pub tracked: u64,
}

impl Retained<Status> {
    /// Sorted unique paths changed in staging, conflicts, the work tree or
    /// intent-to-add. The returned immutable list uses the same repository
    /// memory account. This convenience operation has no inherited deadline.
    pub fn modified(&self) -> Result<Retained<Vec<Vec<u8>>>> {
        let mut scratch = self.output();
        let count = self
            .staged
            .len()
            .checked_add(self.unmerged.len())
            .and_then(|n| n.checked_add(self.worktree.len()))
            .and_then(|n| n.checked_add(self.intent_to_add.len()))
            .ok_or_else(|| {
                crate::CannotTell::new(Reason::BudgetSize, "modified path count overflow")
            })?;
        let mut paths = scratch.vec(count)?;
        paths.extend(self.staged.iter().map(|c| c.path.as_slice()));
        paths.extend(self.unmerged.iter().map(Vec::as_slice));
        paths.extend(self.worktree.iter().map(|c| c.path.as_slice()));
        paths.extend(self.intent_to_add.iter().map(Vec::as_slice));
        paths.sort_unstable();
        paths.dedup();
        let mut output = self.output();
        let mut owned = output.vec(paths.len())?;
        for path in paths {
            owned.push(output.bytes(path)?);
        }
        Ok(output.finish(owned))
    }
}

/// A staged blob that the work tree no longer holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedDivergence {
    pub path: Vec<u8>,
    /// The staged blob id.
    pub oid: Oid,
    /// The work-tree path is missing (as opposed to holding other bytes).
    pub missing: bool,
}

fn class(mode: u32) -> u8 {
    match mode {
        MODE_FILE | MODE_EXEC => 0,
        MODE_LINK => 1,
        _ => 2,
    }
}

/// Merge-join HEAD's files with the index. Both are sorted by path bytes.
#[cfg(test)]
fn visit_changes(
    head: &[TreeFile],
    idx: &[&IndexEntry],
    b: &Budget,
    mut emit: impl FnMut(&[u8], Option<ChangeKind>) -> Result<()>,
) -> Result<()> {
    let (mut i, mut j) = (0usize, 0usize);
    while i < head.len() || j < idx.len() {
        if (i + j) % 256 == 0 {
            b.tick()?;
        }
        // An intent-to-add entry is not in the index as far as HEAD is concerned.
        while j < idx.len() && idx[j].intent_to_add && idx[j].stage == 0 {
            j += 1;
        }
        if i >= head.len() && j >= idx.len() {
            break;
        }
        let group_end = |j: usize| {
            let mut e = j + 1;
            while e < idx.len() && idx[e].path == idx[j].path {
                e += 1;
            }
            e
        };
        let ord = match (head.get(i), idx.get(j)) {
            (Some(h), Some(x)) => h.path.as_slice().cmp(x.path.as_slice()),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, _) => std::cmp::Ordering::Greater,
        };
        match ord {
            std::cmp::Ordering::Less => {
                emit(&head[i].path, Some(ChangeKind::Deleted))?;
                i += 1;
            }
            std::cmp::Ordering::Greater | std::cmp::Ordering::Equal => {
                let end = group_end(j);
                let conflicted = idx[j..end].iter().any(|e| e.stage != 0);
                if conflicted {
                    emit(&idx[j].path, None)?;
                } else if ord == std::cmp::Ordering::Greater {
                    emit(&idx[j].path, Some(ChangeKind::Added))?;
                } else {
                    let (h, x) = (&head[i], &idx[j]);
                    if h.mode != x.mode || h.oid != x.oid {
                        emit(
                            &x.path,
                            Some(if class(h.mode) != class(x.mode) {
                                ChangeKind::TypeChanged
                            } else {
                                ChangeKind::Modified
                            }),
                        )?;
                    }
                }
                if ord == std::cmp::Ordering::Equal {
                    i += 1;
                }
                j = end;
            }
        }
    }
    Ok(())
}

/// Merge-join HEAD files with the sorted index. Only changed output paths are
/// copied; both exact container sizes and each copy are admitted first.
#[cfg(test)]
pub(crate) fn head_vs_index(
    head: &[TreeFile],
    idx: &[&IndexEntry],
    b: &Budget,
) -> Result<Retained<StagedChanges>> {
    let (mut changed, mut conflicts) = (0usize, 0usize);
    visit_changes(head, idx, b, |_, kind| {
        if kind.is_some() {
            changed += 1;
        } else {
            conflicts += 1;
        }
        Ok(())
    })?;
    let mut output = b.output();
    let mut staged = output.vec(changed)?;
    let mut unmerged = output.vec(conflicts)?;
    visit_changes(head, idx, b, |path, kind| {
        let path = output.bytes(path)?;
        match kind {
            Some(kind) => staged.push(StagedChange { path, kind }),
            None => unmerged.push(path),
        }
        Ok(())
    })?;
    Ok(output.finish((staged, unmerged)))
}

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

/// The tree id each directory of the index would have, with the range of
/// index entries under it. `None` when the index cannot be written as a
/// tree (conflicts, intent-to-add).
#[cfg(test)]
struct DirOid<'e> {
    // Prefix slices borrow the already charged index paths, including '/'.
    path: &'e [u8],
    value: (Oid, usize, usize),
    tree_bytes: u64,
}

#[cfg(test)]
struct DirOids<'e> {
    records: Vec<DirOid<'e>>,
    // Fields drop in declaration order: retain the charge until records free.
    _memory: Reservation,
}

#[cfg(test)]
impl DirOids<'_> {
    fn get(&self, path: &[u8]) -> Option<&(Oid, usize, usize)> {
        self.records
            .binary_search_by(|d| d.path.cmp(path))
            .ok()
            .map(|i| &self.records[i].value)
    }
}

#[cfg(test)]
struct HashFrame {
    record: usize,
    hasher: Option<ObjectHasher>,
}

#[cfg(test)]
fn allocation_bytes(count: usize, size: usize) -> Result<u64> {
    count
        .checked_mul(size)
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| {
            crate::error::CannotTell::new(
                Reason::BudgetMemory,
                "index directory allocation overflow",
            )
        })
}

#[cfg(test)]
fn leaf_mode(mode: u32) -> Result<&'static [u8]> {
    match mode {
        MODE_FILE => Ok(b"100644 "),
        MODE_EXEC => Ok(b"100755 "),
        MODE_LINK => Ok(b"120000 "),
        MODE_GITLINK => Ok(b"160000 "),
        _ => ct(Reason::CorruptIndex, "invalid index tree entry mode"),
    }
}

#[cfg(test)]
fn add_tree_bytes(record: &mut DirOid<'_>, name_len: usize, mode_len: usize) -> Result<()> {
    record.tree_bytes = record
        .tree_bytes
        .checked_add(
            allocation_bytes(name_len, 1)?
                .checked_add((mode_len + 21) as u64)
                .ok_or_else(|| {
                    crate::error::CannotTell::new(
                        Reason::BudgetMemory,
                        "index tree length overflow",
                    )
                })?,
        )
        .ok_or_else(|| {
            crate::error::CannotTell::new(Reason::BudgetMemory, "index tree length overflow")
        })?;
    Ok(())
}

/// Construct directory ids without copying paths or materializing serialized
/// trees. Two exact-capacity allocations are charged before construction: the
/// retained sorted record table and the temporary stack (including hash state).
/// Their Vec capacities are fixed for the entire operation; no growth/realloc
/// peak occurs. This counts Rust allocation payloads, not allocator metadata,
/// allocator rounding, inline stack variables or the index's separately
/// accounted backing paths.
#[cfg(test)]
fn index_dir_oids<'e, 'b>(entries: &'e [IndexEntry], b: &'b Budget) -> Result<Option<DirOids<'e>>> {
    b.tick()?;
    if entries.len() as u64 > b.limits.max_index_entries {
        return ct(Reason::BudgetCount, "too many index tree entries");
    }
    // Allocation-free preflight, including conflict/intent-to-add entries.
    // The root counts toward MAX_TREE_DEPTH, just as in flatten_tree.
    let mut count = 1usize;
    let mut depth = 1usize;
    let mut previous: &[u8] = &[];
    let mut writable = true;
    for e in entries {
        b.tick()?;
        if e.path.len() > MAX_PATH {
            return ct(Reason::UnsupportedPath, "a path longer than 64 KiB");
        }
        let common = previous
            .iter()
            .zip(&e.path)
            .take_while(|(a, b)| a == b)
            .count();
        let mut frames = 1usize;
        for (at, byte) in e.path.iter().enumerate() {
            if *byte == b'/' {
                frames += 1;
                if frames > MAX_TREE_DEPTH {
                    return ct(Reason::UnsupportedPath, "trees nested deeper than 1024");
                }
                if at >= common {
                    count = count.checked_add(1).ok_or_else(|| {
                        crate::error::CannotTell::new(
                            Reason::BudgetMemory,
                            "index directory count overflow",
                        )
                    })?;
                }
            }
        }
        depth = depth.max(frames);
        writable &= e.stage == 0 && !e.intent_to_add;
        previous = &e.path;
    }
    if !writable {
        return Ok(None);
    }
    let memory = b
        .reserve(allocation_bytes(count, std::mem::size_of::<DirOid<'_>>())?)
        .map_err(|error| {
            if error.reason == Reason::BudgetMemory {
                crate::CannotTell::new(
                    Reason::BudgetMemory,
                    "index directory table exceeds managed-payload budget",
                )
            } else {
                error
            }
        })?;
    let mut records: Vec<DirOid<'e>> = Vec::new();
    records.try_reserve_exact(count).map_err(|_| {
        crate::error::CannotTell::new(
            Reason::BudgetMemory,
            "cannot allocate index directory table",
        )
    })?;
    let _stack_memory = b.reserve(allocation_bytes(depth, std::mem::size_of::<HashFrame>())?)?;
    let mut stack: Vec<HashFrame> = Vec::new();
    stack.try_reserve_exact(depth).map_err(|_| {
        crate::error::CannotTell::new(
            Reason::BudgetMemory,
            "cannot allocate index directory stack",
        )
    })?;
    records.push(DirOid {
        path: &[],
        value: (Oid([0; 20]), 0, entries.len()),
        tree_bytes: 0,
    });
    stack.push(HashFrame {
        record: 0,
        hasher: None,
    });

    // First pass records exact immediate-entry lengths for each tree header.
    // Opening order is byte-path order because the parsed index is sorted.
    for (i, e) in entries.iter().enumerate() {
        b.tick()?;
        while !e
            .path
            .starts_with(records[stack.last().expect("root frame").record].path)
        {
            let f = stack.pop().expect("directory frame");
            records[f.record].value.2 = i;
        }
        let mut parent = stack.last().expect("root frame").record;
        let base = records[parent].path.len();
        let mut name_start = base;
        for at in base..e.path.len() {
            if e.path[at] == b'/' {
                add_tree_bytes(&mut records[parent], at - name_start, b"40000 ".len())?;
                let record = records.len();
                records.push(DirOid {
                    path: &e.path[..=at],
                    value: (Oid([0; 20]), i, entries.len()),
                    tree_bytes: 0,
                });
                stack.push(HashFrame {
                    record,
                    hasher: None,
                });
                parent = record;
                name_start = at + 1;
            }
        }
        add_tree_bytes(
            &mut records[parent],
            e.path.len() - name_start,
            leaf_mode(e.mode)?.len(),
        )?;
    }
    debug_assert_eq!(records.len(), count);
    stack.clear();

    fn finish(stack: &mut Vec<HashFrame>, records: &mut [DirOid<'_>]) -> Result<()> {
        let f = stack.pop().expect("directory frame");
        let oid = f.hasher.expect("hashing pass").finish()?;
        records[f.record].value.0 = oid;
        if let Some(parent) = stack.last_mut() {
            let path = records[f.record].path;
            let name = path[..path.len() - 1]
                .rsplit(|c| *c == b'/')
                .next()
                .expect("directory name");
            let h = parent.hasher.as_mut().expect("hashing pass");
            h.update(b"40000 ");
            h.update(name);
            h.update(&[0]);
            h.update(&oid.0);
        }
        Ok(())
    }
    stack.push(HashFrame {
        record: 0,
        hasher: Some(ObjectHasher::new("tree", records[0].tree_bytes)),
    });
    let mut next = 1usize;
    for (i, e) in entries.iter().enumerate() {
        b.tick()?;
        while !e
            .path
            .starts_with(records[stack.last().expect("root frame").record].path)
        {
            finish(&mut stack, &mut records)?;
        }
        while next < records.len() && records[next].value.1 == i {
            stack.push(HashFrame {
                record: next,
                hasher: Some(ObjectHasher::new("tree", records[next].tree_bytes)),
            });
            next += 1;
        }
        let frame = stack.last_mut().expect("root frame");
        let name = &e.path[records[frame.record].path.len()..];
        let h = frame.hasher.as_mut().expect("hashing pass");
        h.update(leaf_mode(e.mode)?);
        h.update(name);
        h.update(&[0]);
        h.update(&e.oid.0);
    }
    while !stack.is_empty() {
        finish(&mut stack, &mut records)?;
    }
    Ok(Some(DirOids {
        records,
        _memory: memory,
    }))
}

/// Directory components borrow the immutable admitted index paths. Only the
/// chain container is allocated here; backend handle internals are excluded.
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
struct Ctx<'a> {
    filemode: bool,
    symlinks: bool,
    index_mtime: Option<(u32, u32)>,
    force_hash: bool,
    budget: &'a Budget,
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
fn racy(e: &IndexEntry, index_mtime: Option<(u32, u32)>) -> bool {
    let Some((is, ins)) = index_mtime else {
        return true;
    };
    if e.mtime.0 != is {
        return e.mtime.0 > is;
    }
    e.mtime.1 == 0 || ins == 0 || e.mtime.1 >= ins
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
        let want = buf.len().min(left as usize);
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

type ScanRows = Charged<Vec<(usize, WorktreeChangeKind)>>;
type ScanResult = Result<ScanRows>;

#[derive(Debug, Clone, Copy)]
struct WorkerPlan {
    per: usize,
    workers: usize,
}

impl WorkerPlan {
    fn new(entries: usize, selected: usize) -> Self {
        let selected = selected.max(1).min(entries.max(1));
        let per = entries.div_ceil(selected).max(1);
        Self {
            per,
            workers: entries.div_ceil(per),
        }
    }
}

fn worker_storage_bytes<R>(workers: usize) -> Result<u64> {
    fn bytes<T>(count: usize) -> Result<u64> {
        std::alloc::Layout::array::<T>(count)
            .ok()
            .and_then(|layout| u64::try_from(layout.size()).ok())
            .ok_or_else(|| {
                crate::error::CannotTell::new(
                    Reason::BudgetMemory,
                    "work-tree worker container layout overflow",
                )
            })
    }
    let roots = bytes::<R>(workers)?;
    let handles = bytes::<std::thread::ScopedJoinHandle<'_, ScanResult>>(workers)?;
    let results = bytes::<ScanResult>(workers)?;
    roots
        .checked_add(handles)
        .and_then(|n| n.checked_add(results))
        .ok_or_else(|| {
            crate::error::CannotTell::new(
                Reason::BudgetMemory,
                "work-tree worker container size overflow",
            )
        })
}

fn worker_vec<T>(capacity: usize) -> Result<Vec<T>> {
    let mut out = Vec::new();
    out.try_reserve_exact(capacity).map_err(|_| {
        crate::error::CannotTell::new(Reason::BudgetMemory, "allocate work-tree worker container")
    })?;
    Ok(out)
}

struct WorkerHandles<'scope> {
    handles: Vec<std::thread::ScopedJoinHandle<'scope, ScanResult>>,
}

impl Drop for WorkerHandles<'_> {
    fn drop(&mut self) {
        // Explicitly join remaining workers during caller unwinding before
        // the other backing containers drop. The outer scope also waits for
        // children; this guard establishes that earlier storage-drop ordering.
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

/// Fixed root/handle/result-container payloads only. Backend-root internals,
/// thread runtime allocations/stacks remain outside this charge. Worker result
/// buffers have separate storage-bound admissions. The reservation outlives the scope and all its joins.
fn scan_workers_with<R, Open, Run, BeforeSpawn>(
    entries: &[&IndexEntry],
    plan: WorkerPlan,
    b: &Budget,
    open: Open,
    run: Run,
    before_spawn: BeforeSpawn,
) -> ScanResult
where
    R: Send,
    Open: FnMut() -> Result<R>,
    Run: Fn(R, usize, &[&IndexEntry]) -> ScanResult + Sync,
    BeforeSpawn: FnMut(usize) -> std::io::Result<()>,
{
    scan_workers_during_with(entries, plan, b, open, run, before_spawn, || Ok(()))
        .map(|(_, rows)| rows)
}

/// Run `during` on the caller while the existing scoped scan workers execute.
/// Caller errors take priority, but no result is selected before every join.
fn scan_workers_during_with<R, Open, Run, BeforeSpawn, During, T>(
    entries: &[&IndexEntry],
    plan: WorkerPlan,
    b: &Budget,
    mut open: Open,
    run: Run,
    mut before_spawn: BeforeSpawn,
    during: During,
) -> Result<(T, ScanRows)>
where
    R: Send,
    Open: FnMut() -> Result<R>,
    Run: Fn(R, usize, &[&IndexEntry]) -> ScanResult + Sync,
    BeforeSpawn: FnMut(usize) -> std::io::Result<()>,
    During: FnOnce() -> Result<T>,
{
    let admission = (|| {
        b.tick()?;
        b.reserve(worker_storage_bytes::<R>(plan.workers)?)
    })();
    let mut containers = match admission {
        Ok(memory) => Some(memory),
        Err(error) => {
            during()?;
            return Err(error);
        }
    };
    std::thread::scope(|scope| {
        let preparation = (|| {
            b.tick()?;
            let mut roots = worker_vec(plan.workers)?;
            b.tick()?;
            let results: Vec<ScanResult> = worker_vec(plan.workers)?;
            b.tick()?;
            let handles = WorkerHandles {
                handles: worker_vec(plan.workers)?,
            };
            for _ in 0..plan.workers {
                b.tick()?;
                roots.push(open()?);
            }
            Ok((roots, results, handles))
        })();
        let (roots, results, handles) = match preparation {
            Ok(prepared) => prepared,
            Err(error) => {
                // Preparation started no worker. Drop all its storage and
                // admission before the caller attempts staged validation.
                drop(containers.take());
                during()?;
                return Err(error);
            }
        };
        let mut roots = roots;
        let mut results = results;
        // Declared last: unwinding joins children before either other
        // container is dropped. roots.drain() keeps its backing storage here.
        let mut handles = handles;
        let mut failure = None;
        let mut offset = 0usize;
        for (worker, (root, chunk)) in roots.drain(..).zip(entries.chunks(plan.per)).enumerate() {
            if let Err(error) = b.tick() {
                failure = Some(error);
                break;
            }
            let base = offset;
            offset += chunk.len();
            let run = &run;
            let started = before_spawn(worker).and_then(|()| {
                std::thread::Builder::new().spawn_scoped(scope, move || run(root, base, chunk))
            });
            match started {
                Ok(handle) => handles.handles.push(handle),
                Err(error) => {
                    failure = Some(io_err(&error, "spawn work-tree worker"));
                    break;
                }
            }
        }
        let caller = during();
        // No early return after launching: every started worker is joined,
        // even when preparation/spawn or another worker failed or panicked.
        for handle in handles.handles.drain(..) {
            results.push(
                handle.join().unwrap_or_else(|_| {
                    ct(Reason::Unsupported, "a work-tree worker thread panicked")
                }),
            );
        }
        let caller = caller?;
        if let Some(error) = failure {
            return Err(error);
        }
        let mut all = Buffer::new(b);
        for result in results {
            for row in result?.iter().copied() {
                all.push(row)?;
            }
        }
        Ok((caller, all.finish()))
    })
}

fn status_overlap_plan(entries: usize, selected: usize) -> Option<WorkerPlan> {
    (entries >= 4096 && selected > 1).then(|| WorkerPlan::new(entries, selected - 1))
}

/// Status reserves one selected execution slot for caller-side staged work.
/// Work-tree-only APIs retain their original worker plan and serial behavior.
fn status_scan_during_with<R, Open, Run, During, T>(
    entries: &[&IndexEntry],
    selected: usize,
    b: &Budget,
    mut open: Open,
    run: Run,
    during: During,
) -> Result<(T, ScanRows)>
where
    R: Send,
    Open: FnMut() -> Result<R>,
    Run: Fn(R, usize, &[&IndexEntry]) -> ScanResult + Sync,
    During: FnOnce() -> Result<T>,
{
    if let Some(plan) = status_overlap_plan(entries.len(), selected) {
        scan_workers_during_with(entries, plan, b, open, run, |_| Ok(()), during)
    } else {
        let caller = during()?;
        let rows = run(open()?, 0, entries)?;
        Ok((caller, rows))
    }
}

fn scan_chunk(root: Dir, base: usize, entries: &[&IndexEntry], ctx: &Ctx<'_>) -> ScanResult {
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

type StatusPrep<'e, 'b> = (Charged<Status>, Buffer<'b, &'e IndexEntry>);

/// The existing category census/fill, independently owned so a failure releases
/// every partial allocation before staged validation establishes error priority.
fn prepare_status<'e, 'b>(idx: &'e Index, b: &'b Budget) -> Result<StatusPrep<'e, 'b>> {
    let mut output = b.output();
    let stage_zero = || idx.entries.iter().filter(|e| e.stage == 0);
    let mut st = Status {
        tracked: idx.entries.len() as u64,
        gitlinks: output.vec(stage_zero().filter(|e| e.mode == MODE_GITLINK).count())?,
        hidden: output.vec(
            stage_zero()
                .filter(|e| e.mode != MODE_GITLINK && (e.skip_worktree || e.assume_unchanged))
                .count(),
        )?,
        intent_to_add: output.vec(
            stage_zero()
                .filter(|e| e.mode != MODE_GITLINK && e.intent_to_add)
                .count(),
        )?,
        ..Status::default()
    };
    let mut to_check = Buffer::new(b);
    for (i, e) in idx.entries.iter().enumerate() {
        if i % 256 == 0 {
            b.tick()?;
        }
        if e.stage != 0 {
            continue;
        }
        if e.mode == MODE_GITLINK {
            st.gitlinks.push(output.bytes(&e.path)?);
            continue;
        }
        if e.skip_worktree || e.assume_unchanged {
            st.hidden.push(output.bytes(&e.path)?);
        }
        if e.intent_to_add {
            st.intent_to_add.push(output.bytes(&e.path)?);
            continue;
        }
        if e.skip_worktree || e.assume_unchanged {
            continue;
        }
        to_check.push(e)?;
    }
    Ok((output.finish_charged(st), to_check))
}

#[cfg(test)]
#[path = "../tests/unit/status_workers.rs"]
mod worker_tests;

#[cfg(test)]
#[path = "../tests/unit/status_overlap.rs"]
mod overlap_tests;

impl GitRepo {
    /// The index (stage 0 and conflict entries), checksum-verified.
    pub fn index(&self) -> Result<crate::Retained<Index>> {
        let b = self.budget();
        self.index_with(&b)
    }

    fn index_with(&self, b: &Budget) -> Result<crate::Retained<Index>> {
        let Some((f, len)) = self.git_dir.open_file("index")? else {
            return Ok(b.output().finish(Index {
                version: 2,
                entries: Vec::new(),
                file_mtime: None,
            }));
        };
        let mtime = f
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as u32, d.subsec_nanos()));
        let bytes = crate::fsio::read_all(f, len, b.limits.max_index, "index", b)?;
        parse_index(&bytes, mtime, b)
    }

    /// Compare each validated stored HEAD leaf directly with the sorted index.
    /// All stored trees are read, hash-checked and parsed before success, even
    /// after the index has been exhausted. Only changed paths are copied.
    pub(crate) fn staged_with(&self, idx: &Index, b: &Budget) -> Result<Retained<StagedChanges>> {
        let mut merge = streamed::Merge::new(&idx.entries, b);
        let Some(head) = self.refs_store().head(b)?.oid else {
            return merge.finish();
        };
        let o = self.odb.read(&head, b)?;
        if o.kind != Kind::Commit {
            return ct(
                Reason::CorruptObject,
                format!("HEAD {head} is a {}, not a commit", o.kind.name()),
            );
        }
        let c = parse_commit(&o.data, b)?;
        walk_tree(
            &self.odb,
            &c.tree,
            b,
            &mut |_, _| false,
            &mut |path, mode, oid| merge.visit(path, mode, oid),
        )?;
        merge.finish()
    }

    /// HEAD against the index: staged changes and conflicted paths.
    pub fn head_vs_index(&self) -> Result<Retained<StagedChanges>> {
        let b = self.budget();
        let idx = self.index_with(&b)?;
        self.staged_with(&idx, &b)
    }

    fn thread_count(&self, n: usize) -> usize {
        if n < 4096 {
            return 1;
        }
        let auto = std::thread::available_parallelism()
            .map_or(4, |p| p.get())
            .min(8);
        if self.limits.threads == 0 {
            auto
        } else {
            self.limits.threads
        }
    }

    /// Check entries against the work tree; returns the changed ones as
    /// (position in `entries`, outcome).
    fn scan(
        &self,
        entries: &[&IndexEntry],
        index_mtime: Option<(u32, u32)>,
        force_hash: bool,
        b: &Budget,
    ) -> ScanResult {
        let ctx = Ctx {
            filemode: self.filemode,
            symlinks: self.symlinks,
            index_mtime,
            force_hash,
            budget: b,
        };
        let run = |root, base, chunk: &[&IndexEntry]| scan_chunk(root, base, chunk, &ctx);
        let plan = WorkerPlan::new(entries.len(), self.thread_count(entries.len()));
        if plan.workers <= 1 {
            return run(self.work.reopen()?, 0, entries);
        }
        scan_workers_with(entries, plan, b, || self.work.reopen(), run, |_| Ok(()))
    }

    /// Everything about changes: staged, unmerged, work tree, hidden,
    /// intent-to-add, and (when asked) untracked.
    pub fn status(&self, opts: StatusOptions) -> Result<Retained<Status>> {
        let b = self.budget();
        let idx = self.index_with(&b)?;
        let (prepared, to_check) = match prepare_status(&idx, &b) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.staged_with(&idx, &b)?;
                return Err(error);
            }
        };
        let mut output = b.output();
        let mut st = output.absorb(prepared);
        let ctx = Ctx {
            filemode: self.filemode,
            symlinks: self.symlinks,
            index_mtime: idx.file_mtime,
            force_hash: false,
            budget: &b,
        };
        let (staged, changes) = status_scan_during_with(
            &to_check,
            self.thread_count(to_check.len()),
            &b,
            || self.work.reopen(),
            |root, base, chunk| scan_chunk(root, base, chunk, &ctx),
            || self.staged_with(&idx, &b),
        )?;
        let (staged, unmerged) = output.take(staged);
        st.staged = staged;
        st.unmerged = unmerged;
        st.worktree = output.vec(changes.len())?;
        for (i, kind) in changes.iter().copied() {
            st.worktree.push(WorktreeChange {
                path: output.bytes(&to_check[i].path)?,
                kind,
            });
        }
        if opts.untracked {
            st.untracked = Some(output.take(self.untracked_with(&idx, &b)?));
        }
        Ok(output.finish(st))
    }

    /// Staged blobs (added, modified or retyped relative to HEAD) whose bytes
    /// the work tree no longer holds: the index is the only place those
    /// bytes are named. Raw bytes are compared; no filters.
    pub fn staged_divergent(&self) -> Result<Retained<Vec<StagedDivergence>>> {
        let b = self.budget();
        let idx = self.index_with(&b)?;
        let staged = self.staged_with(&idx, &b)?;
        let mut entries = Buffer::new(&b);
        for (i, c) in staged.0.iter().enumerate() {
            if i % 256 == 0 {
                b.tick()?;
            }
            if c.kind == ChangeKind::Deleted {
                continue;
            }
            let Ok(pos) = idx.entries.binary_search_by(|e| {
                e.path
                    .as_slice()
                    .cmp(c.path.as_slice())
                    .then(e.stage.cmp(&0))
            }) else {
                continue;
            };
            let e = &idx.entries[pos];
            if e.mode != MODE_GITLINK && e.oid != EMPTY_BLOB {
                entries.push(e)?;
            }
        }
        let changes = self.scan(&entries, idx.file_mtime, true, &b)?;
        let mut output = b.output();
        let mut out = output.vec(
            changes
                .iter()
                .filter(|(_, kind)| *kind != WorktreeChangeKind::ModeChanged)
                .count(),
        )?;
        for (i, kind) in changes.iter().copied() {
            if kind == WorktreeChangeKind::ModeChanged {
                continue;
            }
            out.push(StagedDivergence {
                path: output.bytes(&entries[i].path)?,
                oid: entries[i].oid,
                missing: matches!(
                    kind,
                    WorktreeChangeKind::Deleted | WorktreeChangeKind::TypeChanged
                ),
            });
        }
        Ok(output.finish(out))
    }

    /// Files in the work tree that are not in the index, as raw paths.
    /// A directory that holds its own `.git` and is not a tracked gitlink is
    /// listed once, with a trailing `/`, and not entered (like `git ls-files
    /// --others`). No ignore rules are applied: this is informational, and
    /// ignored files are listed.
    pub fn untracked(&self) -> Result<Retained<Vec<Vec<u8>>>> {
        let b = self.budget();
        let idx = self.index_with(&b)?;
        self.untracked_with(&idx, &b)
    }

    fn untracked_with(&self, idx: &Index, b: &Budget) -> Result<Retained<Vec<Vec<u8>>>> {
        let tracked = |p: &[u8]| {
            idx.entries
                .binary_search_by(|e| e.path.as_slice().cmp(p))
                .is_ok()
        };
        let is_gitlink = |p: &[u8]| {
            idx.entries
                .binary_search_by(|e| e.path.as_slice().cmp(p))
                .ok()
                .is_some_and(|i| idx.entries[i].mode == MODE_GITLINK)
        };
        let mut output = b.output();
        let mut out = Buffer::new(b);
        let mut stack = Buffer::new(b);
        stack.push((Buffer::<u8>::new(b).finish(), self.work.reopen()?))?;
        while let Some((prefix, dir)) = stack.pop() {
            b.tick()?;
            // The rooted backend owns its directory enumeration buffers. Reader
            // copies, traversal containers and returned paths are admitted here.
            let entries = dir.list_here(b.limits.max_listed, "work tree directory")?;
            let is_root = prefix.is_empty();
            if !is_root && entries.iter().any(|e| e.name == ".git") {
                if !is_gitlink(&prefix[..prefix.len() - 1]) {
                    if out.len() as u64 >= b.limits.max_listed {
                        return ct(Reason::BudgetCount, "too many untracked files");
                    }
                    out.push(output.absorb(prefix))?;
                }
                continue;
            }
            for e in entries {
                let name = name_bytes(&e.name)?;
                if is_root && name == b".git" {
                    continue;
                }
                let mut full = Buffer::new(b);
                full.extend_from_slice(&prefix)?;
                full.extend_from_slice(name)?;
                match e.kind {
                    EntryKind::Dir => {
                        if let Some(sub) = dir.sub_lenient(&e.name)? {
                            full.push(b'/')?;
                            stack.push((full.finish(), sub))?;
                        }
                    }
                    _ if !tracked(&full) => {
                        if out.len() as u64 >= b.limits.max_listed {
                            return ct(Reason::BudgetCount, "too many untracked files");
                        }
                        out.push(output.absorb(full.finish()))?;
                    }
                    _ => {}
                }
            }
        }
        out.as_mut_slice().sort_unstable();
        let paths = output.absorb(out.finish());
        Ok(output.finish(paths))
    }
}

fn name_bytes(n: &OsStr) -> Result<&[u8]> {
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
#[path = "../tests/unit/status_cursor.rs"]
mod cursor_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::Limits;
    use crate::hash::hash_object;
    use crate::index::build::entry;

    fn directory_budget(memory: u64) -> Budget {
        Budget::new(&Limits {
            memory,
            ..Limits::default()
        })
    }

    fn directory_peak(count: usize, depth: usize) -> u64 {
        allocation_bytes(count, std::mem::size_of::<DirOid<'_>>()).unwrap()
            + allocation_bytes(depth, std::mem::size_of::<HashFrame>()).unwrap()
    }

    fn serialized(mode: &[u8], name: &[u8], oid: Oid) -> Vec<u8> {
        let mut bytes = mode.to_vec();
        bytes.extend_from_slice(name);
        bytes.push(0);
        bytes.extend_from_slice(&oid.0);
        bytes
    }

    #[test]
    fn directory_hashes_ranges_and_git_order() {
        let mut entries = vec![
            entry("a-b", 1),
            entry("a.c", 2),
            entry("a/deep/x", 3),
            entry("a/z", 4),
            entry("a0/f", 5),
            entry("z", 6),
        ];
        entries[0].mode = MODE_EXEC;
        entries[1].mode = MODE_LINK;
        entries[5].mode = MODE_GITLINK;
        let deep = hash_object("tree", &serialized(b"100644 ", b"x", entries[2].oid)).unwrap();
        let mut a_bytes = serialized(b"40000 ", b"deep", deep);
        a_bytes.extend(serialized(b"100644 ", b"z", entries[3].oid));
        let a = hash_object("tree", &a_bytes).unwrap();
        let a0 = hash_object("tree", &serialized(b"100644 ", b"f", entries[4].oid)).unwrap();
        let mut root = serialized(b"100755 ", b"a-b", entries[0].oid);
        root.extend(serialized(b"120000 ", b"a.c", entries[1].oid));
        root.extend(serialized(b"40000 ", b"a", a));
        root.extend(serialized(b"40000 ", b"a0", a0));
        root.extend(serialized(b"160000 ", b"z", entries[5].oid));
        let b = directory_budget(directory_peak(4, 3));
        let dirs = index_dir_oids(&entries, &b).unwrap().unwrap();
        assert_eq!(
            dirs.get(b""),
            Some(&(hash_object("tree", &root).unwrap(), 0, 6))
        );
        assert_eq!(dirs.get(b"a/"), Some(&(a, 2, 4)));
        assert_eq!(dirs.get(b"a/deep/"), Some(&(deep, 2, 3)));
        assert_eq!(dirs.get(b"a0/"), Some(&(a0, 4, 5)));
        assert!(dirs.get(b"missing/").is_none());
        for record in &dirs.records[1..] {
            assert!(
                entries
                    .iter()
                    .any(|e| std::ptr::eq(e.path.as_ptr(), record.path.as_ptr())),
                "directory keys must borrow index backing allocations"
            );
        }
    }

    #[test]
    fn directory_charge_survives_builder_and_releases_on_drop() {
        let entries = vec![entry("a/b", 1), entry("c", 2)];
        let peak = directory_peak(2, 2);
        let b = directory_budget(peak);
        let dirs = index_dir_oids(&entries, &b).unwrap().unwrap();
        let retained = allocation_bytes(2, std::mem::size_of::<DirOid<'_>>()).unwrap();
        assert_eq!(b.live(), retained, "scratch stack released after hashing");
        assert_eq!(
            b.reserve(peak - retained + 1).unwrap_err().reason,
            Reason::BudgetMemory,
            "a consumer cannot reuse the live directory table charge"
        );
        assert!(dirs.get(b"a/").is_some());
        drop(dirs);
        assert_eq!(b.live(), 0);
        let _whole = b.reserve(peak).unwrap();
    }

    #[test]
    fn directory_low_budget_refuses_and_unwinds_allocations() {
        let entries = vec![entry("a/b", 1)];
        for memory in [0, 1, directory_peak(2, 2) - 1] {
            let b = directory_budget(memory);
            let failure = index_dir_oids(&entries, &b).err().expect("must refuse");
            assert_eq!(failure.reason, Reason::BudgetMemory);
            assert_eq!(b.live(), 0, "failed construction must release every guard");
        }
        let b = directory_budget(directory_peak(2, 2));
        let mut bad = entry("a/b", 1);
        bad.mode = 0;
        assert_eq!(
            index_dir_oids(&[bad], &b).err().unwrap().reason,
            Reason::CorruptIndex
        );
        assert_eq!(
            b.live(),
            0,
            "failure after stack/table allocation must unwind"
        );
    }

    #[test]
    fn empty_directory_still_has_a_charged_root() {
        let b = directory_budget(directory_peak(1, 1));
        let dirs = index_dir_oids(&[], &b).unwrap().unwrap();
        assert_eq!(
            dirs.get(b""),
            Some(&(hash_object("tree", b"").unwrap(), 0, 0))
        );
        assert!(b.live() > 0);
        drop(dirs);
        assert_eq!(b.live(), 0);
        let zero = directory_budget(0);
        assert_eq!(
            index_dir_oids(&[], &zero).err().unwrap().reason,
            Reason::BudgetMemory
        );
    }

    #[test]
    fn directory_width_has_no_serialized_buffer_allocation() {
        let entries: Vec<_> = (0..4096).map(|i| entry(&format!("f{i:04}"), 1)).collect();
        let b = directory_budget(directory_peak(1, 1));
        let dirs = index_dir_oids(&entries, &b).unwrap().unwrap();
        let mut bytes = Vec::new();
        for e in &entries {
            bytes.extend(serialized(b"100644 ", &e.path, e.oid));
        }
        assert_eq!(
            dirs.get(b""),
            Some(&(hash_object("tree", &bytes).unwrap(), 0, entries.len()))
        );
        assert_eq!(b.live(), std::mem::size_of::<DirOid<'_>>() as u64);
    }

    #[test]
    fn many_directories_are_preallocated_and_charged() {
        let entries: Vec<_> = (0..2048).map(|i| entry(&format!("d{i:04}/x"), 1)).collect();
        let peak = directory_peak(entries.len() + 1, 2);
        let low = directory_budget(peak - 1);
        assert_eq!(
            index_dir_oids(&entries, &low).err().unwrap().reason,
            Reason::BudgetMemory
        );
        assert_eq!(low.live(), 0);
        let b = directory_budget(peak);
        let dirs = index_dir_oids(&entries, &b).unwrap().unwrap();
        assert_eq!(dirs.records.len(), entries.len() + 1);
        assert_eq!(dirs.get(b"d2047/").unwrap().1, 2047);
        assert_eq!(
            b.live(),
            allocation_bytes(entries.len() + 1, std::mem::size_of::<DirOid<'_>>()).unwrap()
        );
    }

    #[test]
    fn directory_depth_and_path_limits_are_preflighted() {
        let accepted = format!("{}x", "a/".repeat(MAX_TREE_DEPTH - 1));
        let entries = vec![entry(&accepted, 1)];
        let b = directory_budget(directory_peak(MAX_TREE_DEPTH, MAX_TREE_DEPTH));
        let dirs = index_dir_oids(&entries, &b).unwrap().unwrap();
        assert_eq!(dirs.records.len(), MAX_TREE_DEPTH);
        drop(dirs);
        assert_eq!(b.live(), 0);
        // With no headroom, UnsupportedPath proves the guard preceded reserve.
        for path in [
            format!("{}x", "a/".repeat(MAX_TREE_DEPTH)),
            "x".repeat(MAX_PATH + 1),
        ] {
            let zero = directory_budget(0);
            assert_eq!(
                index_dir_oids(&[entry(&path, 1)], &zero)
                    .err()
                    .unwrap()
                    .reason,
                Reason::UnsupportedPath
            );
            assert_eq!(zero.live(), 0);
        }
        let longest = vec![entry(&"x".repeat(MAX_PATH), 1)];
        let b = directory_budget(directory_peak(1, 1));
        assert!(index_dir_oids(&longest, &b).unwrap().is_some());
        assert_eq!(b.live(), 0, "temporary result drops its retained charge");
    }

    #[test]
    fn directory_fallback_limits_and_timeout_allocate_nothing() {
        for intent in [false, true] {
            let mut e = entry("a/b", 1);
            if intent {
                e.intent_to_add = true;
            } else {
                e.stage = 1;
            }
            let b = directory_budget(0);
            assert!(index_dir_oids(&[e], &b).unwrap().is_none());
            assert_eq!(b.live(), 0);
        }
        let count = Budget::new(&Limits {
            max_index_entries: 0,
            ..Limits::default()
        });
        assert_eq!(
            index_dir_oids(&[entry("a", 1)], &count)
                .err()
                .unwrap()
                .reason,
            Reason::BudgetCount
        );
        let timeout = Budget::new(&Limits {
            time: std::time::Duration::ZERO,
            ..Limits::default()
        });
        assert_eq!(
            index_dir_oids(&[], &timeout).err().unwrap().reason,
            Reason::BudgetTime
        );
        assert_eq!(
            allocation_bytes(usize::MAX, 2).unwrap_err().reason,
            Reason::BudgetMemory
        );
        assert_eq!(count.live(), 0);
        assert_eq!(timeout.live(), 0);
    }

    fn tf(path: &str, mode: u32, fill: u8) -> TreeFile {
        TreeFile {
            path: path.as_bytes().to_vec(),
            mode,
            oid: Oid([fill; 20]),
        }
    }

    #[test]
    fn merge_join_classifies() {
        let head = vec![
            tf("a", MODE_FILE, 1),
            tf("b", MODE_FILE, 2),
            tf("c", MODE_FILE, 3),
            tf("d", MODE_FILE, 4),
            tf("e", MODE_LINK, 5),
        ];
        let mut conflict1 = entry("d", 4);
        conflict1.stage = 1;
        let mut conflict2 = entry("d", 9);
        conflict2.stage = 2;
        let mut link_now_file = entry("e", 5);
        link_now_file.mode = MODE_FILE;
        let idx = [
            entry("a", 1), // same
            entry("b", 9), // modified
            conflict1,     // d: conflicted
            conflict2,
            link_now_file, // e: retyped
            entry("f", 6), // added
        ];
        let idx: Vec<&IndexEntry> = idx.iter().collect();
        let answer = head_vs_index(&head, &idx, &Budget::new(&Limits::default())).unwrap();
        let (staged, unmerged) = &*answer;
        let got: Vec<(&[u8], ChangeKind)> =
            staged.iter().map(|s| (s.path.as_slice(), s.kind)).collect();
        assert_eq!(
            got,
            vec![
                (&b"b"[..], ChangeKind::Modified),
                (&b"c"[..], ChangeKind::Deleted),
                (&b"e"[..], ChangeKind::TypeChanged),
                (&b"f"[..], ChangeKind::Added),
            ]
        );
        assert_eq!(unmerged, &vec![b"d".to_vec()]);
    }

    #[test]
    fn retained_status_changes_share_budget_until_final_alias_drop() {
        let b = directory_budget(1 << 20);
        let head = [tf("a", MODE_FILE, 1)];
        let entries = [entry("a", 2), entry("b", 3)];
        let refs: Vec<_> = entries.iter().collect();
        let answer = head_vs_index(&head, &refs, &b).unwrap();
        let held = b.live();
        assert!(held > 0);
        let alias = answer.clone();
        drop(answer);
        assert_eq!(b.live(), held);
        let next = Budget::with_account(&b.limits, b.account());
        drop(b);
        assert_eq!(next.live(), held);
        std::thread::spawn(move || {
            assert_eq!(alias.0.len(), 2);
            drop(alias);
        })
        .join()
        .unwrap();
        assert_eq!(next.live(), 0);
    }

    #[test]
    fn modified_paths_are_unique_sorted_and_have_an_independent_owner() {
        let b = directory_budget(1 << 20);
        let mut output = b.output();
        let mut staged = output.vec(2).unwrap();
        staged.push(StagedChange {
            path: output.bytes(b"z").unwrap(),
            kind: ChangeKind::Modified,
        });
        staged.push(StagedChange {
            path: output.bytes(b"a").unwrap(),
            kind: ChangeKind::Added,
        });
        let mut worktree = output.vec(1).unwrap();
        worktree.push(WorktreeChange {
            path: output.bytes(b"z").unwrap(),
            kind: WorktreeChangeKind::Modified,
        });
        let status = output.finish(Status {
            staged,
            worktree,
            ..Status::default()
        });
        let original_charge = b.live();
        let paths = status.modified().unwrap();
        let path_charge = b.live() - original_charge;
        assert_eq!(&**paths, &[b"a".to_vec(), b"z".to_vec()]);
        assert_eq!(path_charge, (2 * std::mem::size_of::<Vec<u8>>() + 2) as u64);
        drop(status);
        assert_eq!(
            b.live(),
            path_charge,
            "result does not pin source or temporary refs"
        );
        let alias = paths.clone();
        drop(paths);
        assert_eq!(b.live(), path_charge);
        drop(alias);
        assert_eq!(b.live(), 0);
    }

    #[test]
    fn staged_output_low_memory_refuses_without_leaking_charge() {
        let head = [tf("a", MODE_FILE, 1)];
        let b = directory_budget(std::mem::size_of::<StagedChange>() as u64);
        let error = head_vs_index(&head, &[], &b).unwrap_err();
        assert_eq!(error.reason, Reason::BudgetMemory);
        assert_eq!(b.live(), 0);
    }

    #[test]
    fn racy_rule() {
        let mut e = entry("a", 1);
        e.mtime = (100, 0);
        assert!(racy(&e, Some((100, 5))), "same second, no nanoseconds");
        assert!(!racy(&e, Some((101, 0))));
        assert!(racy(&e, Some((99, 0))));
        e.mtime = (100, 50);
        assert!(racy(&e, Some((100, 50))));
        assert!(racy(&e, Some((100, 40))));
        assert!(!racy(&e, Some((100, 60))));
        assert!(racy(&e, None));
    }
}
