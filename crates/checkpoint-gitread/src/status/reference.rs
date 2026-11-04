//! Independent test reference algorithms for status and index trees.

use super::{class, ChangeKind, StagedChange, StagedChanges};
use crate::budget::{Budget, Limits, Reservation};
use crate::error::{ct, Reason, Result};
use crate::hash::{ObjectHasher, Oid};
use crate::index::IndexEntry;
use crate::objects::{
    TreeFile, MAX_PATH, MAX_TREE_DEPTH, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK,
};
use crate::retained::Retained;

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
pub(super) fn directory_budget(memory: u64) -> Budget {
    Budget::new(&Limits {
        memory,
        ..Limits::default()
    })
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::hash::hash_object;
    use crate::index::build::entry;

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
}
