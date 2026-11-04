//! Exact included/excluded commit reachability and tag peeling.

use super::{Reach, ReachOpts, RefSet};
use crate::budget::Budget;
use crate::error::{ct, Reason, Result};
use crate::hash::Oid;
use crate::objects::{parse_commit, parse_tag};
use crate::odb::Kind;
use crate::refs::RefList;
use crate::repo::GitRepo;
use crate::retained::{Buffer, Retained};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

impl GitRepo {
    pub(super) fn refuse_shallow(&self) -> Result<()> {
        if self.location.shallow {
            return ct(
                Reason::Shallow,
                "the repository is shallow: history questions cannot be answered exactly",
            );
        }
        Ok(())
    }

    pub(crate) fn parents_of(
        &self,
        oid: &Oid,
        b: &Budget,
    ) -> Result<Rc<crate::retained::Charged<Vec<Oid>>>> {
        if let Some((p, _entry)) = self.parents.borrow().get(oid) {
            return Ok(Rc::clone(p));
        }
        let o = self.odb.read(oid, b)?;
        if o.kind != Kind::Commit {
            return ct(
                Reason::CorruptObject,
                format!("{oid} is a {}, not a commit", o.kind.name()),
            );
        }
        let c = parse_commit(&o.data, b)?;
        let p = c.parents;
        let mut cache = self.parents.borrow_mut();
        if (cache.len() as u64) < b.limits.max_commits {
            let entry = b.reserve(
                std::mem::size_of::<(Oid, Rc<crate::retained::Charged<Vec<Oid>>>)>() as u64,
            )?;
            cache.try_reserve(1).map_err(|_| {
                crate::CannotTell::new(Reason::BudgetMemory, "allocate parent cache entry")
            })?;
            cache.insert(*oid, (Rc::clone(&p), entry));
        }
        Ok(p)
    }

    /// Peel tags until a commit; trees and blobs select nothing.
    pub(super) fn peel(&self, oid: &Oid, b: &Budget) -> Result<Option<Oid>> {
        let mut cur = *oid;
        for _ in 0..32 {
            let o = self.odb.read(&cur, b)?;
            match o.kind {
                Kind::Commit => return Ok(Some(cur)),
                Kind::Tag => cur = parse_tag(&o.data)?.0,
                Kind::Tree | Kind::Blob => return Ok(None),
            }
        }
        ct(Reason::Cycle, format!("tags from {oid} nest too deep"))
    }

    pub(super) fn set_commits(
        &self,
        sets: &[RefSet],
        b: &Budget,
        refs: &mut Option<Retained<RefList>>,
    ) -> Result<BTreeSet<Oid>> {
        let mut raw = Buffer::new(b);
        for s in sets {
            match s {
                RefSet::Oid(o) => raw.push(*o)?,
                RefSet::Ref(n) => {
                    if let Some(oid) = self.lookup_ref(n, b)? {
                        raw.push(oid)?;
                    }
                }
                RefSet::Head => {
                    if let Some(oid) = self.refs_store().head(b)?.oid {
                        raw.push(oid)?;
                    }
                }
                RefSet::Heads | RefSet::Tags | RefSet::Remotes | RefSet::AllRefs => {
                    if refs.is_none() {
                        self.check_replace(b)?;
                        *refs = Some(self.refs_store().all(b)?);
                    }
                    let prefix = match s {
                        RefSet::Heads => "refs/heads/",
                        RefSet::Tags => "refs/tags/",
                        RefSet::Remotes => "refs/remotes/",
                        _ => "refs/",
                    };
                    if let Some(l) = refs.as_ref() {
                        for r in l.with_prefix(prefix) {
                            raw.push(r.oid)?;
                        }
                    }
                }
            }
        }
        let mut peeled: HashMap<Oid, Option<Oid>> = HashMap::new();
        let mut out = BTreeSet::new();
        for &o in raw.iter() {
            let p = match peeled.get(&o) {
                Some(p) => *p,
                None => {
                    let p = self.peel(&o, b)?;
                    b.hold(std::mem::size_of::<(Oid, Option<Oid>)>() as u64)?;
                    peeled.try_reserve(1).map_err(|_| {
                        crate::CannotTell::new(Reason::BudgetMemory, "allocate peeled-object entry")
                    })?;
                    peeled.insert(o, p);
                    p
                }
            };
            if let Some(p) = p {
                if !out.contains(&p) {
                    b.hold(std::mem::size_of::<Oid>() as u64)?;
                    out.insert(p);
                }
            }
        }
        Ok(out)
    }

    /// The commits a selector names (peeled, sorted, deduplicated).
    pub fn resolve_set(&self, set: &RefSet) -> Result<Retained<Vec<Oid>>> {
        let b = self.budget();
        let mut refs = None;
        let commits = self.set_commits(std::slice::from_ref(set), &b, &mut refs)?;
        let mut output = b.output();
        let mut ids = output.vec(commits.len())?;
        ids.extend(commits.iter().copied());
        Ok(output.finish(ids))
    }

    /// Commits reachable from any of `include` and from none of `exclude`:
    /// `git rev-list --count include --not exclude`, exactly.
    pub fn reach(
        &self,
        include: &[RefSet],
        exclude: &[RefSet],
        opts: ReachOpts,
    ) -> Result<Retained<Reach>> {
        self.refuse_shallow()?;
        let b = self.budget();
        let mut refs = None;
        let inc = self.set_commits(include, &b, &mut refs)?;
        let exc = self.set_commits(exclude, &b, &mut refs)?;
        self.reach_inner(&inc, &exc, opts, &b)
    }

    /// [`GitRepo::reach`] for explicit commit ids (each must exist and be a
    /// commit or a tag of one).
    pub fn reach_oids(
        &self,
        include: &[Oid],
        exclude: &[Oid],
        opts: ReachOpts,
    ) -> Result<Retained<Reach>> {
        self.refuse_shallow()?;
        let b = self.budget();
        let mut sets_i = Buffer::new(&b);
        let mut sets_e = Buffer::new(&b);
        for oid in include {
            sets_i.push(RefSet::Oid(*oid))?;
        }
        for oid in exclude {
            sets_e.push(RefSet::Oid(*oid))?;
        }
        let mut refs = None;
        let inc = self.set_commits(&sets_i, &b, &mut refs)?;
        let exc = self.set_commits(&sets_e, &b, &mut refs)?;
        self.reach_inner(&inc, &exc, opts, &b)
    }

    pub(super) fn reach_inner(
        &self,
        inc: &BTreeSet<Oid>,
        exc: &BTreeSet<Oid>,
        opts: ReachOpts,
        b: &Budget,
    ) -> Result<Retained<Reach>> {
        let max = b.limits.max_commits;
        let mut visited = 0u64;
        // Close the excluded side.
        let mut seen_exc: HashSet<Oid> = HashSet::new();
        let mut stack = Buffer::new(b);
        for oid in exc {
            stack.push(*oid)?;
        }
        while let Some(c) = stack.pop() {
            if seen_exc.contains(&c) {
                continue;
            }
            b.hold(64)?;
            seen_exc.try_reserve(1).map_err(|_| {
                crate::CannotTell::new(Reason::BudgetMemory, "allocate excluded-commit entry")
            })?;
            seen_exc.insert(c);
            visited += 1;
            if visited > max {
                return ct(
                    Reason::BudgetCount,
                    format!("more than {max} commits visited"),
                );
            }
            if visited.is_multiple_of(1024) {
                b.tick()?;
            }
            for parent in self.parents_of(&c, b)?.iter() {
                stack.push(*parent)?;
            }
        }
        // Walk the included side around it.
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut output = b.output();
        let mut ids = Buffer::new(b);
        let mut count = 0u64;
        let mut truncated = false;
        stack = Buffer::new(b);
        for oid in inc {
            stack.push(*oid)?;
        }
        while let Some(c) = stack.pop() {
            if seen_exc.contains(&c) || seen.contains(&c) {
                continue;
            }
            b.hold(64)?;
            seen.try_reserve(1).map_err(|_| {
                crate::CannotTell::new(Reason::BudgetMemory, "allocate reached-commit entry")
            })?;
            seen.insert(c);
            visited += 1;
            if visited > max {
                return ct(
                    Reason::BudgetCount,
                    format!("more than {max} commits visited"),
                );
            }
            if visited.is_multiple_of(1024) {
                b.tick()?;
            }
            count += 1;
            if ids.len() < opts.max_ids {
                ids.push(c)?;
            } else {
                truncated = true;
            }
            for parent in self.parents_of(&c, b)?.iter() {
                stack.push(*parent)?;
            }
        }
        ids.as_mut_slice().sort_unstable();
        let ids = output.absorb(ids.finish());
        Ok(output.finish(Reach {
            count,
            ids,
            ids_truncated: truncated,
        }))
    }

    /// Whether `oid` exists and is a commit.
    pub fn commit_exists(&self, oid: &Oid) -> Result<bool> {
        let b = self.budget();
        if !self.odb.has(oid, &b)? {
            return Ok(false);
        }
        Ok(self.odb.read(oid, &b)?.kind == Kind::Commit)
    }
}
