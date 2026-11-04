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

use crate::budget::Budget;
use crate::error::{ct, Reason, Result};
use crate::hash::{Oid, EMPTY_BLOB};
use crate::index::{parse_index, Index, IndexEntry};
#[cfg(test)]
use crate::objects::TreeFile;
use crate::objects::{parse_commit, walk_tree, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
use crate::odb::Kind;
use crate::repo::GitRepo;
use crate::retained::{Buffer, Charged, Retained};
use checkpoint_fs::backend::EntryKind;

#[cfg(test)]
mod reference;
mod streamed;
mod workers;
mod worktree;
#[cfg(test)]
pub(crate) use reference::head_vs_index;
use workers::{scan_workers_with, status_scan_during_with, ScanResult, WorkerPlan};
#[cfg(test)]
use worktree::racy;
use worktree::{name_bytes, scan_chunk, Ctx};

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

#[cfg(test)]
mod tests;
