//! Merge a fully validated tree walk with the sorted index, copying changes only.

use super::*;
use crate::retained::Output;

pub(super) struct Merge<'a> {
    staged: Buffer<'a, StagedChange>,
    unmerged: Buffer<'a, Vec<u8>>,
    // Storage above drops before the admission for its path allocations.
    output: Output,
    entries: &'a [IndexEntry],
    next: usize,
    budget: &'a Budget,
}

impl<'a> Merge<'a> {
    pub(super) fn new(entries: &'a [IndexEntry], budget: &'a Budget) -> Self {
        Self {
            staged: Buffer::new(budget),
            unmerged: Buffer::new(budget),
            output: budget.output(),
            entries,
            next: 0,
            budget,
        }
    }

    fn skip_intent(&mut self) -> Result<()> {
        while self
            .entries
            .get(self.next)
            .is_some_and(|e| e.stage == 0 && e.intent_to_add)
        {
            self.budget.tick()?;
            self.next += 1;
        }
        Ok(())
    }

    fn emit(&mut self, path: &[u8], kind: Option<ChangeKind>) -> Result<()> {
        let path = self.output.bytes(path)?;
        match kind {
            Some(kind) => self.staged.push(StagedChange { path, kind }),
            None => self.unmerged.push(path),
        }
    }

    /// Consume one index path group, optionally paired with its HEAD entry.
    fn index_group(&mut self, head: Option<(u32, Oid)>) -> Result<()> {
        self.budget.tick()?;
        let start = self.next;
        let entry = &self.entries[start];
        let mut end = start + 1;
        while end < self.entries.len() && self.entries[end].path == entry.path {
            self.budget.tick()?;
            end += 1;
        }
        let conflict = self.entries[start..end].iter().any(|e| e.stage != 0);
        if conflict {
            self.emit(&entry.path, None)?;
        } else if let Some((mode, oid)) = head {
            if entry.mode != mode || entry.oid != oid {
                self.emit(
                    &entry.path,
                    Some(if class(mode) != class(entry.mode) {
                        ChangeKind::TypeChanged
                    } else {
                        ChangeKind::Modified
                    }),
                )?;
            }
        } else {
            self.emit(&entry.path, Some(ChangeKind::Added))?;
        }
        self.next = end;
        Ok(())
    }

    pub(super) fn visit(&mut self, path: &[u8], mode: u32, oid: Oid) -> Result<()> {
        loop {
            self.budget.tick()?;
            self.skip_intent()?;
            match self.entries.get(self.next).map(|e| path.cmp(&e.path)) {
                None | Some(std::cmp::Ordering::Less) => {
                    return self.emit(path, Some(ChangeKind::Deleted));
                }
                Some(std::cmp::Ordering::Equal) => return self.index_group(Some((mode, oid))),
                Some(std::cmp::Ordering::Greater) => self.index_group(None)?,
            }
        }
    }

    /// Called only after the tree walker returns success. An exhausted index
    /// never stops traversal or hides corruption in a later subtree.
    pub(super) fn finish(mut self) -> Result<Retained<StagedChanges>> {
        self.skip_intent()?;
        while self.next < self.entries.len() {
            self.index_group(None)?;
            self.skip_intent()?;
        }
        let staged = self.output.absorb(self.staged.finish());
        let unmerged = self.output.absorb(self.unmerged.finish());
        Ok(self.output.finish((staged, unmerged)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &[u8], mode: u32, oid: Oid, stage: u8) -> IndexEntry {
        IndexEntry {
            path: path.to_vec(),
            stage,
            mode,
            oid,
            size: 0,
            ctime: (0, 0),
            mtime: (0, 0),
            dev: 0,
            ino: 0,
            uid: 0,
            gid: 0,
            assume_unchanged: false,
            skip_worktree: false,
            intent_to_add: false,
        }
    }

    #[test]
    fn streaming_matches_vector_merge_across_path_and_entry_matrix() {
        let names: &[&[u8]] = &[b"a", b"a-b", b"a.c", b"a/x", b"a0", b"z", b"\xff"];
        let modes = [MODE_FILE, MODE_EXEC, MODE_LINK, MODE_GITLINK];
        for mask in 0..128 {
            let mut head = Vec::new();
            let mut index = Vec::new();
            for (i, path) in names.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    head.push(TreeFile {
                        path: path.to_vec(),
                        mode: modes[i % 4],
                        oid: Oid([1; 20]),
                    });
                }
                match (mask + i) % 5 {
                    0 => {}
                    1 => {
                        for stage in 1..=3 {
                            index.push(entry(path, modes[i % 4], Oid([stage; 20]), stage));
                        }
                    }
                    n => {
                        let mut e = entry(
                            path,
                            modes[(i + n % 2) % 4],
                            Oid([if n == 2 { 1 } else { 2 }; 20]),
                            0,
                        );
                        e.intent_to_add = n == 4;
                        index.push(e);
                    }
                }
            }
            let budget = Budget::new(&crate::Limits::default());
            let refs: Vec<_> = index.iter().collect();
            let reference = head_vs_index(&head, &refs, &budget).unwrap();
            let mut streamed = Merge::new(&index, &budget);
            for leaf in &head {
                streamed.visit(&leaf.path, leaf.mode, leaf.oid).unwrap();
            }
            let answer = streamed.finish().unwrap();
            assert_eq!(answer, reference, "entry matrix {mask}");
            drop(answer);
            drop(reference);
            assert_eq!(budget.live(), 0, "no result or traversal charge remains");
        }
    }
}
