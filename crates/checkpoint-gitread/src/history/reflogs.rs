//! Reflog/stash observation and commits retained only by reflogs.

use super::{Reach, ReachOpts, RefSet, ReflogScope, StashEntry};
use crate::budget::Budget;
use crate::error::{ct, Reason, Result};
use crate::hash::Oid;
use crate::reflog::{read_reflog, reflog_names, ReflogEntry};
use crate::refs::valid_refname;
use crate::repo::GitRepo;
use crate::retained::{Buffer, Retained};
use std::collections::{BTreeSet, HashMap};

impl GitRepo {
    fn reflog_dir(&self, name: &str) -> &crate::fsio::Dir {
        let per_worktree = name == "HEAD"
            || (self.location.linked
                && ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
                    .iter()
                    .any(|p| name.starts_with(p)));
        if per_worktree {
            &self.git_dir
        } else {
            &self.common
        }
    }

    /// One reflog, oldest entry first. `name` is `HEAD` or a full ref name.
    /// `None` = the reflog does not exist.
    pub fn reflog(&self, name: &str) -> Result<Option<Retained<Vec<ReflogEntry>>>> {
        if name != "HEAD" && !(name.starts_with("refs/") && valid_refname(name)) {
            return ct(Reason::BadRef, format!("{name:?} is not a reflog name"));
        }
        let b = self.budget();
        read_reflog(self.reflog_dir(name), name, &b)
    }

    /// Names that have a reflog here: `HEAD` (if it has one) and every
    /// `refs/...` with a file under `logs/`. Sorted.
    pub fn reflog_names(&self) -> Result<Retained<Vec<String>>> {
        let b = self.budget();
        self.reflog_names_inner(&b)
    }

    fn reflog_names_inner(&self, b: &Budget) -> Result<Retained<Vec<String>>> {
        let common = reflog_names(&self.common, b)?;
        let linked = if self.location.linked {
            Some(reflog_names(&self.git_dir, b)?)
        } else {
            None
        };
        let mut names = Buffer::new(b);
        if self.git_dir.meta("logs/HEAD")?.is_some() {
            names.push("HEAD")?;
        }
        for name in common.iter() {
            names.push(name.as_str())?;
        }
        if let Some(linked) = &linked {
            for name in linked.iter() {
                names.push(name.as_str())?;
            }
        }
        names.as_mut_slice().sort_unstable();
        let mut unique = 0;
        for i in 0..names.len() {
            let name = names[i];
            if unique == 0 || names[unique - 1] != name {
                names.as_mut_slice()[unique] = name;
                unique += 1;
            }
        }
        names.truncate(unique);
        let mut output = b.output();
        let mut out = output.vec(names.len())?;
        for name in names.iter() {
            out.push(output.string(name)?);
        }
        Ok(output.finish(out))
    }

    /// The stash, newest first.
    pub fn stashes(&self) -> Result<Retained<Vec<StashEntry>>> {
        let b = self.budget();
        let mut output = b.output();
        let log = read_reflog(self.reflog_dir("refs/stash"), "refs/stash", &b)?;
        let mut entries = output.vec(log.as_ref().map_or(0, |v| v.len()))?;
        if let Some(log) = log {
            for (index, e) in log.iter().rev().enumerate() {
                entries.push(StashEntry {
                    index,
                    oid: e.new,
                    message: output.string(&e.message)?,
                    time: e.time,
                });
            }
        }
        Ok(output.finish(entries))
    }

    /// `git rev-list --reflog --not --glob='refs/*'`: commits that some
    /// reflog mentions and no ref reaches. They are the work that only the
    /// reflog keeps alive.
    pub fn reflog_only(&self, scope: ReflogScope, opts: ReachOpts) -> Result<Retained<Reach>> {
        self.refuse_shallow()?;
        let b = self.budget();
        self.check_replace(&b)?;
        let mut positives = Buffer::new(&b);
        fn collect(into: &mut Buffer<'_, Oid>, entries: &[ReflogEntry]) -> Result<()> {
            for e in entries {
                for o in [e.old, e.new] {
                    if !o.is_null() {
                        into.push(o)?;
                    }
                }
            }
            Ok(())
        }
        for name in self.reflog_names_inner(&b)?.iter() {
            if let Some(log) = read_reflog(self.reflog_dir(name), name, &b)? {
                collect(&mut positives, &log)?;
            }
        }
        if scope == ReflogScope::AllWorktrees {
            for w in self.worktrees_with(&b)?.iter() {
                if w.is_current {
                    continue;
                }
                let dir = match &w.id {
                    Some(id) => self
                        .common
                        .sub_path(&b.text(&["worktrees/", id])?)?
                        .ok_or_else(|| {
                            crate::error::CannotTell::new(
                                Reason::Worktree,
                                "registry entry vanished",
                            )
                        })?,
                    None => self.common.reopen()?,
                };
                if let Some(log) = read_reflog(&dir, "HEAD", &b)? {
                    collect(&mut positives, &log)?;
                }
                if let Some(oid) = w.head.oid {
                    positives.push(oid)?;
                }
            }
            if let Some(oid) = self.refs_store().head(&b)?.oid {
                positives.push(oid)?;
            }
        }
        let mut peeled: HashMap<Oid, Option<Oid>> = HashMap::new();
        let mut inc = BTreeSet::new();
        for &o in positives.iter() {
            let p = match peeled.get(&o) {
                Some(p) => *p,
                None => {
                    let p = self.peel(&o, &b)?;
                    b.hold(std::mem::size_of::<(Oid, Option<Oid>)>() as u64)?;
                    peeled.try_reserve(1).map_err(|_| {
                        crate::CannotTell::new(Reason::BudgetMemory, "allocate peeled-object entry")
                    })?;
                    peeled.insert(o, p);
                    p
                }
            };
            if let Some(p) = p {
                if !inc.contains(&p) {
                    b.hold(std::mem::size_of::<Oid>() as u64)?;
                    inc.insert(p);
                }
            }
        }
        let mut refs = None;
        let exc = self.set_commits(&[RefSet::AllRefs], &b, &mut refs)?;
        self.reach_inner(&inc, &exc, opts, &b)
    }
}
