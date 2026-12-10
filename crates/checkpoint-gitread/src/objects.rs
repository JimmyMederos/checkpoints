//! Parsing of commits, tags and trees. Strict: anything that is not exactly
//! what git writes is a [`Reason::CorruptObject`].

use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::hash::Oid;
use crate::odb::{Kind, Odb};
#[cfg(test)]
use crate::retained::Retained;
use crate::retained::{Buffer, Charged};
use std::rc::Rc;

pub(crate) const MODE_DIR: u32 = 0o040000;
pub(crate) const MODE_FILE: u32 = 0o100644;
pub(crate) const MODE_EXEC: u32 = 0o100755;
pub(crate) const MODE_LINK: u32 = 0o120000;
pub(crate) const MODE_GITLINK: u32 = 0o160000;

const MAX_PARENTS: usize = 4096;

#[derive(Debug)]
pub(crate) struct Commit {
    pub tree: Oid,
    pub parents: std::rc::Rc<crate::retained::Charged<Vec<Oid>>>,
}

fn bad(what: &str, why: &str) -> CannotTell {
    CannotTell::new(Reason::CorruptObject, format!("{what}: {why}"))
}

fn hex_after(line: &[u8], key: &[u8]) -> Option<Oid> {
    let rest = line.strip_prefix(key)?.strip_prefix(b" ")?;
    Oid::from_hex(rest)
}

pub(crate) fn parse_commit(data: &[u8], budget: &Budget) -> Result<Commit> {
    let mut lines = data.split(|c| *c == b'\n');
    let first = lines.next().unwrap_or(&[]);
    let tree = hex_after(first, b"tree").ok_or_else(|| bad("commit", "no tree line"))?;
    let count = lines
        .clone()
        .take_while(|l| l.starts_with(b"parent "))
        .count();
    if count > MAX_PARENTS {
        return Err(bad("commit", "too many parents"));
    }
    let memory = budget.reserve((count * std::mem::size_of::<Oid>()) as u64)?;
    let mut parents = Vec::new();
    parents
        .try_reserve_exact(count)
        .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate commit parents"))?;
    for l in lines {
        if l.starts_with(b"parent ") {
            let p = hex_after(l, b"parent").ok_or_else(|| bad("commit", "bad parent line"))?;
            if parents.len() >= MAX_PARENTS {
                return Err(bad("commit", "too many parents"));
            }
            parents.push(p);
        } else {
            break;
        }
    }
    Ok(Commit {
        tree,
        parents: std::rc::Rc::new(crate::retained::Charged::new(parents, memory)),
    })
}

/// The object a tag points at, and its type name.
pub(crate) fn parse_tag(data: &[u8]) -> Result<(Oid, &[u8])> {
    let mut lines = data.split(|c| *c == b'\n');
    let first = lines.next().unwrap_or(&[]);
    let obj = hex_after(first, b"object").ok_or_else(|| bad("tag", "no object line"))?;
    let ty = lines
        .next()
        .and_then(|l| l.strip_prefix(b"type "))
        .ok_or_else(|| bad("tag", "no type line"))?;
    Ok((obj, ty))
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
}

fn is_dot_git(n: &[u8]) -> bool {
    n.eq_ignore_ascii_case(b".git")
}

const TREE_SCAN_CHUNK: usize = 128 << 10;

/// One entry's scanner work, replenished only by a real deadline check. Counts
/// logical input bytes, including both comparison inputs; allocation and output
/// copying are separate operations outside this scan/comparison bound.
struct TreeScanWork<'b> {
    budget: &'b Budget,
    remaining: usize,
}

impl<'b> TreeScanWork<'b> {
    fn start(budget: &'b Budget) -> Result<Self> {
        budget.tick()?;
        Ok(Self {
            budget,
            remaining: TREE_SCAN_CHUNK,
        })
    }

    fn refill(&mut self) -> Result<()> {
        self.budget.tick()?;
        self.remaining = TREE_SCAN_CHUNK;
        Ok(())
    }

    fn spend(&mut self, bytes: usize) -> Result<()> {
        self.remaining = self.remaining.checked_sub(bytes).ok_or_else(|| {
            CannotTell::new(Reason::BudgetSize, "tree scan work accounting underflow")
        })?;
        Ok(())
    }

    fn fixed(&mut self, bytes: usize) -> Result<()> {
        if bytes > TREE_SCAN_CHUNK {
            return ct(Reason::BudgetSize, "tree fixed work exceeds one scan chunk");
        }
        if bytes > self.remaining {
            self.refill()?;
        }
        self.spend(bytes)
    }

    fn one_span(&mut self, left: usize) -> Result<usize> {
        if self.remaining == 0 {
            self.refill()?;
        }
        Ok(left.min(self.remaining))
    }

    fn pair_span(&mut self, left: usize) -> Result<usize> {
        if self.remaining < 2 {
            self.refill()?;
        }
        Ok(left.min(self.remaining / 2))
    }
}

fn find_tree_byte(data: &[u8], byte: u8, work: &mut TreeScanWork<'_>) -> Result<Option<usize>> {
    let mut offset = 0usize;
    while offset < data.len() {
        let span = work.one_span(data.len() - offset)?;
        let chunk = &data[offset..offset + span];
        if let Some(at) = chunk.iter().position(|b| *b == byte) {
            work.spend(at + 1)?;
            return Ok(Some(offset + at));
        }
        work.spend(span)?;
        offset += span;
    }
    Ok(None)
}

#[derive(Debug)]
struct BorrowedTreeEntry<'a> {
    mode: u32,
    name: &'a [u8],
    oid: Oid,
}

/// Strict preflight scanner; the materializing test oracle also uses it twice.
struct TreeScanner<'a, 'b> {
    data: &'a [u8],
    at: usize,
    previous: Option<(&'a [u8], u32)>,
    budget: &'b Budget,
}

impl<'a, 'b> TreeScanner<'a, 'b> {
    fn new(data: &'a [u8], budget: &'b Budget) -> Self {
        Self {
            data,
            at: 0,
            previous: None,
            budget,
        }
    }

    fn next(&mut self) -> Result<Option<BorrowedTreeEntry<'a>>> {
        let mut work = TreeScanWork::start(self.budget)?;
        if self.at == self.data.len() {
            return Ok(None);
        }
        let sp = find_tree_byte(&self.data[self.at..], b' ', &mut work)?
            .ok_or_else(|| bad("tree", "no mode terminator"))?
            + self.at;
        let mode_digits = &self.data[self.at..sp];
        if mode_digits.is_empty() || mode_digits.len() > 7 {
            return Err(bad("tree", "bad mode"));
        }
        // The digit validation and fold each inspect the repository bytes.
        work.fixed(2 * mode_digits.len())?;
        if !mode_digits.iter().all(|c| (b'0'..=b'7').contains(c)) {
            return Err(bad("tree", "bad mode"));
        }
        let mode = mode_digits
            .iter()
            .fold(0u32, |a, c| a * 8 + u32::from(c - b'0'));
        if !matches!(
            mode,
            MODE_DIR | MODE_FILE | MODE_EXEC | MODE_LINK | MODE_GITLINK
        ) {
            return ct(
                Reason::CorruptObject,
                format!("tree: unsupported entry mode {mode:o}"),
            );
        }
        let nul = find_tree_byte(&self.data[sp..], 0, &mut work)?
            .ok_or_else(|| bad("tree", "no name terminator"))?
            + sp;
        let name = &self.data[sp + 1..nul];
        if name.is_empty() || find_tree_byte(name, b'/', &mut work)?.is_some() {
            return Err(bad("tree", "bad entry name"));
        }
        work.fixed(1 + 2)?;
        if name == b"." || name == b".." {
            return Err(bad("tree", "bad entry name"));
        }
        work.fixed(if name.len() == 4 { 4 } else { 0 })?;
        if is_dot_git(name) {
            return ct(Reason::UnsupportedPath, "tree: an entry named .git");
        }
        let end = nul
            .checked_add(21)
            .ok_or_else(|| bad("tree", "truncated entry"))?;
        work.fixed(20)?;
        let raw = self
            .data
            .get(nul + 1..end)
            .ok_or_else(|| bad("tree", "truncated entry"))?;
        let oid = Oid(<[u8; 20]>::try_from(raw).map_err(|_| bad("tree", "oid"))?);
        if let Some((previous, previous_mode)) = self.previous {
            if tree_cmp(previous, previous_mode, name, mode, &mut work)? != std::cmp::Ordering::Less
            {
                return Err(bad("tree", "entries out of order or duplicated"));
            }
        }
        self.at = end;
        self.previous = Some((name, mode));
        Ok(Some(BorrowedTreeEntry { mode, name, oid }))
    }
}

fn tree_cmp(
    a: &[u8],
    am: u32,
    b: &[u8],
    bm: u32,
    work: &mut TreeScanWork<'_>,
) -> Result<std::cmp::Ordering> {
    let common = a.len().min(b.len());
    let mut offset = 0usize;
    while offset < common {
        let span = work.pair_span(common - offset)?;
        let end = offset + span;
        work.spend(2 * span)?;
        let order = a[offset..end].cmp(&b[offset..end]);
        if order != std::cmp::Ordering::Equal {
            return Ok(order);
        }
        offset = end;
    }
    // At most one suffix byte remains on the shorter base name. If those
    // bytes match, length determines the remainder of the virtual names.
    work.fixed(2)?;
    let next_a = a
        .get(common)
        .copied()
        .or_else(|| (am == MODE_DIR).then_some(b'/'));
    let next_b = b
        .get(common)
        .copied()
        .or_else(|| (bm == MODE_DIR).then_some(b'/'));
    Ok(next_a.cmp(&next_b).then_with(|| {
        (a.len() + usize::from(am == MODE_DIR)).cmp(&(b.len() + usize::from(bm == MODE_DIR)))
    }))
}

/// Exhaust the strict scanner before any entry can reach the tree walker.
pub(crate) fn validate_tree_count(data: &[u8], budget: &Budget) -> Result<usize> {
    let mut scan = TreeScanner::new(data, budget);
    let mut count = 0usize;
    while scan.next()?.is_some() {
        count = count.checked_add(1).ok_or_else(|| {
            CannotTell::new(Reason::BudgetSize, "tree entry count is not representable")
        })?;
    }
    Ok(count)
}

/// The private constructor validates every byte before retaining the immutable
/// owner. Offsets avoid self-references and do not allocate entry/name storage.
#[derive(Debug)]
struct TreeCursor {
    data: Rc<Charged<Vec<u8>>>,
    at: usize,
}

impl TreeCursor {
    fn new(data: Rc<Charged<Vec<u8>>>, budget: &Budget) -> Result<Self> {
        validate_tree_count(&data, budget)?;
        Ok(Self { data, at: 0 })
    }

    /// Decode framing only: structural, name and ordering checks have already
    /// succeeded over this same immutable owner. Bounds and deadline checks
    /// remain in this pass, including when a single name spans many chunks.
    fn next(&mut self, budget: &Budget) -> Result<Option<BorrowedTreeEntry<'_>>> {
        let mut work = TreeScanWork::start(budget)?;
        self.next_with_work(&mut work)
    }

    fn next_with_work(
        &mut self,
        work: &mut TreeScanWork<'_>,
    ) -> Result<Option<BorrowedTreeEntry<'_>>> {
        if self.at == self.data.len() {
            return Ok(None);
        }
        let tail = self
            .data
            .get(self.at..)
            .ok_or_else(|| bad("tree", "invalid validated cursor"))?;
        // A validated mode has at most seven digits followed by a space.
        let sp = find_tree_byte(&tail[..tail.len().min(8)], b' ', work)?
            .ok_or_else(|| bad("tree", "no mode terminator"))?;
        work.fixed(sp)?;
        let mode = tail[..sp]
            .iter()
            .fold(0u32, |a, c| a * 8 + u32::from(c - b'0'));
        let names = &tail[sp + 1..];
        let nul =
            find_tree_byte(names, 0, work)?.ok_or_else(|| bad("tree", "no name terminator"))?;
        let end = nul
            .checked_add(21)
            .ok_or_else(|| bad("tree", "truncated entry"))?;
        work.fixed(20)?;
        let raw = names
            .get(nul + 1..end)
            .ok_or_else(|| bad("tree", "truncated entry"))?;
        let oid = Oid(<[u8; 20]>::try_from(raw).map_err(|_| bad("tree", "oid"))?);
        self.at = self
            .at
            .checked_add(sp + 1)
            .and_then(|at| at.checked_add(end))
            .ok_or_else(|| bad("tree", "invalid validated cursor"))?;
        Ok(Some(BorrowedTreeEntry {
            mode,
            name: &names[..nul],
            oid,
        }))
    }
}

#[cfg(test)]
fn tree_output_charge(count: usize, names: u64) -> Result<u64> {
    std::alloc::Layout::array::<TreeEntry>(count)
        .ok()
        .and_then(|layout| u64::try_from(layout.size()).ok())
        .and_then(|entries| entries.checked_add(names))
        .ok_or_else(|| {
            CannotTell::new(
                Reason::BudgetSize,
                "tree allocation size is not representable",
            )
        })
}

#[cfg(test)]
fn tree_storage<T>(count: usize) -> Result<Vec<T>> {
    let mut out = Vec::new();
    out.try_reserve_exact(count)
        .map_err(|_| CannotTell::new(Reason::BudgetMemory, "allocate parsed tree storage"))?;
    Ok(out)
}

/// Validate the entire immutable input before admitting fixed output requests.
/// One storage-bound charge covers the records and their owned entry names.
#[cfg(test)]
pub(crate) fn parse_tree(data: &[u8], budget: &Budget) -> Result<Charged<Vec<TreeEntry>>> {
    let mut scan = TreeScanner::new(data, budget);
    let (mut count, mut names) = (0usize, 0u64);
    while let Some(entry) = scan.next()? {
        std::alloc::Layout::array::<u8>(entry.name.len()).map_err(|_| {
            CannotTell::new(Reason::BudgetSize, "tree name size is not representable")
        })?;
        count = count.checked_add(1).ok_or_else(|| {
            CannotTell::new(Reason::BudgetSize, "tree entry count is not representable")
        })?;
        names = u64::try_from(entry.name.len())
            .ok()
            .and_then(|length| names.checked_add(length))
            .ok_or_else(|| {
                CannotTell::new(Reason::BudgetSize, "tree name total is not representable")
            })?;
    }
    let charge = tree_output_charge(count, names)?;
    budget.tick()?;
    let memory = budget.reserve(charge)?;
    let mut out = tree_storage(count)?;
    let mut scan = TreeScanner::new(data, budget);
    for _ in 0..count {
        let entry = scan
            .next()?
            .ok_or_else(|| bad("tree", "entry count changed between passes"))?;
        let mut name = tree_storage(entry.name.len())?;
        name.extend_from_slice(entry.name);
        out.push(TreeEntry {
            mode: entry.mode,
            name,
            oid: entry.oid,
        });
    }
    Ok(Charged::new(out, memory))
}

/// One non-directory entry of a tree, with its full path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(test)]
pub(crate) struct TreeFile {
    pub path: Vec<u8>,
    pub mode: u32,
    pub oid: Oid,
}

pub(crate) const MAX_TREE_DEPTH: usize = 1024;
pub(crate) const MAX_PATH: usize = 1 << 16;

/// Preserve the existing name-only limit; a directory's trailing slash is
/// appended separately after this check, just as in the traversal before.
fn append_tree_name(path: &mut Buffer<'_, u8>, name: &[u8]) -> Result<()> {
    if path
        .len()
        .checked_add(name.len())
        .is_none_or(|length| length > MAX_PATH)
    {
        return ct(Reason::UnsupportedPath, "a path longer than 64 KiB");
    }
    path.extend_from_slice(name)
}

/// Every non-directory entry under `tree`, in path (byte) order. Iterative:
/// a hostile tree cannot overflow the stack. `skip` suppresses output for an
/// unchanged subtree, but never its object validation (including descendants).
#[cfg(test)]
pub(crate) fn flatten_tree(
    odb: &Odb,
    tree: &Oid,
    budget: &Budget,
    skip: &mut dyn FnMut(&[u8], &Oid) -> bool,
) -> Result<Retained<Vec<TreeFile>>> {
    let mut output = budget.output();
    let mut out = Buffer::new(budget);
    walk_tree(odb, tree, budget, skip, &mut |path, mode, oid| {
        out.push(TreeFile {
            path: output.bytes(path)?,
            mode,
            oid,
        })
    })?;
    let out = output.absorb(out.finish());
    Ok(output.finish(out))
}

/// Visit non-directory entries in byte-path order, borrowing the traversal's
/// current path. A visitor never suppresses validation of later entries or
/// descendants. Success is reported only after the entire tree has validated.
pub(crate) type TreeVisitor<'a> = dyn FnMut(&[u8], u32, Oid) -> Result<()> + 'a;

pub(crate) fn walk_tree(
    odb: &Odb,
    tree: &Oid,
    budget: &Budget,
    skip: &mut dyn FnMut(&[u8], &Oid) -> bool,
    visit: &mut TreeVisitor<'_>,
) -> Result<()> {
    struct Frame {
        entries: TreeCursor,
        path_len: usize,
        omit: bool,
    }
    let load = |oid: &Oid| -> Result<TreeCursor> {
        let o = odb.read(oid, budget)?;
        if o.kind != Kind::Tree {
            return ct(
                Reason::CorruptObject,
                format!("{oid} is a {}, not a tree", o.kind.name()),
            );
        }
        TreeCursor::new(o.data, budget)
    };
    let mut path = Buffer::new(budget);
    let mut files_seen = 0u64;
    let mut dirs_seen = 0u64;
    let mut stack = Buffer::new(budget);
    stack.push(Frame {
        entries: load(tree)?,
        path_len: 0,
        omit: skip(&[], tree),
    })?;
    while let Some(top) = stack.last_mut() {
        budget.tick()?;
        let Some(e) = top.entries.next(budget)? else {
            path.truncate(top.path_len);
            stack.pop();
            continue;
        };
        let omit = top.omit;
        let mode = e.mode;
        let oid = e.oid;
        let base = path.len();
        // `path` holds the directory prefix with its trailing slash.
        append_tree_name(&mut path, e.name)?;
        if mode == MODE_DIR {
            if stack.len() >= MAX_TREE_DEPTH {
                return ct(Reason::UnsupportedPath, "trees nested deeper than 1024");
            }
            if dirs_seen >= budget.limits.max_listed {
                return ct(Reason::BudgetCount, "too many tree directories");
            }
            dirs_seen += 1;
            path.push(b'/')?;
            // An equal index-derived id does not prove that the stored object
            // exists or is intact. Still load and traverse every tree.
            let omit = omit || skip(&path, &oid);
            let entries = load(&oid)?;
            stack.push(Frame {
                entries,
                path_len: base,
                omit,
            })?;
        } else {
            if files_seen >= budget.limits.max_index_entries {
                return ct(Reason::BudgetCount, "too many tree entries");
            }
            files_seen += 1;
            if omit {
                path.truncate(base);
                continue;
            }
            visit(&path, mode, oid)?;
            path.truncate(base);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/tree_path.rs"]
mod tree_path_tests;

#[cfg(test)]
#[path = "../tests/unit/tree_cursor.rs"]
mod tree_cursor_tests;

#[cfg(test)]
#[path = "../tests/unit/tree_allocation.rs"]
mod tree_allocation_tests;

#[cfg(test)]
#[path = "../tests/unit/tree_tick.rs"]
mod tree_tick_tests;

#[cfg(test)]
#[path = "../tests/unit/tree_visit.rs"]
mod tree_visit_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(data: &[u8]) -> Result<Charged<Vec<TreeEntry>>> {
        parse_tree(data, &Budget::new(&crate::budget::Limits::default()))
    }

    fn entry(mode: &str, name: &str, fill: u8) -> Vec<u8> {
        let mut v = format!("{mode} {name}\0").into_bytes();
        v.extend_from_slice(&[fill; 20]);
        v
    }

    #[test]
    fn commit_header() {
        let t = "1".repeat(40);
        let p = "2".repeat(40);
        let c = format!("tree {t}\nparent {p}\nparent {p}\nauthor x\n\nmsg\nparent {p}\n");
        let c = parse_commit(c.as_bytes(), &Budget::new(&crate::Limits::default())).unwrap();
        assert_eq!(c.parents.len(), 2);
        assert!(parse_commit(b"parent x\n", &Budget::new(&crate::Limits::default())).is_err());
        assert!(parse_commit(
            format!("tree {}\n", "g".repeat(40)).as_bytes(),
            &Budget::new(&crate::Limits::default())
        )
        .is_err());
        assert!(parse_commit(b"", &Budget::new(&crate::Limits::default())).is_err());
    }

    #[test]
    fn tree_order_is_gits() {
        // "a" (dir) sorts as "a/", after "a-b" and "a.c", before "a0".
        let mut t = Vec::new();
        t.extend(entry("100644", "a-b", 1));
        t.extend(entry("100644", "a.c", 2));
        t.extend(entry("40000", "a", 3));
        t.extend(entry("100644", "a0", 4));
        assert_eq!(parse(&t).unwrap().len(), 4);
        let mut bad_order = Vec::new();
        bad_order.extend(entry("40000", "a", 3));
        bad_order.extend(entry("100644", "a-b", 1));
        assert!(parse(&bad_order).is_err());
    }

    #[test]
    fn tree_refusals() {
        for t in [
            entry("100644", "x", 1)
                .into_iter()
                .take(10)
                .collect::<Vec<_>>(),
            entry("100664", "x", 1),
            entry("100644", "a/b", 1),
            entry("100644", "..", 1),
            entry("100644", "", 1),
            entry("100644", ".GIT", 1),
            entry("1x0644", "x", 1),
            b"100644 noterminator".to_vec(),
        ] {
            assert!(parse(&t).is_err(), "{:?}", String::from_utf8_lossy(&t));
        }
        let mut dup = entry("100644", "x", 1);
        dup.extend(entry("100644", "x", 2));
        assert!(parse(&dup).is_err());
    }
}
