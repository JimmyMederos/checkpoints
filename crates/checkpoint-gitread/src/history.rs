//! History questions: reachability, reflogs, stashes, the worktree registry,
//! remotes and upstreams.
//!
//! Reachability is exact: the commits reachable from the included set and not
//! from the excluded set are found by closing the excluded set first, then
//! walking the included set around it. There is no date heuristic, so clock
//! skew cannot change an answer. Shallow repositories are refused.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use checkpoint_fs::backend::EntryKind;

use crate::budget::Budget;
use crate::error::{ct, Reason, Result};
use crate::fsio::check_component;
use crate::hash::Oid;
use crate::objects::{parse_commit, parse_tag};
use crate::odb::Kind;
use crate::reflog::{read_reflog, reflog_names, ReflogEntry};
use crate::refs::{head_from, parse_ref_content, valid_refname, Head, Raw, RefList};
use crate::repo::GitRepo;
use crate::retained::{Buffer, Charged, Retained};

/// A selector of commits, the way `git rev-list` spells them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefSet {
    /// `HEAD` (nothing when unborn).
    Head,
    /// `--branches`
    Heads,
    /// `--tags`
    Tags,
    /// `--remotes`
    Remotes,
    /// `--glob='refs/*'`
    AllRefs,
    /// One object (peeled to a commit; a tree or blob selects nothing).
    Oid(Oid),
    /// One full ref name (nothing when it does not exist).
    Ref(String),
}

/// Options of a reachability query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReachOpts {
    /// Record at most this many ids (the count is always exact).
    pub max_ids: usize,
}

impl Default for ReachOpts {
    fn default() -> Self {
        ReachOpts { max_ids: 10_000 }
    }
}

/// Commits reachable from the included set and not from the excluded set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reach {
    pub count: u64,
    /// Sorted by id; at most `max_ids` of them.
    pub ids: Vec<Oid>,
    pub ids_truncated: bool,
}

/// Which reflogs [`GitRepo::reflog_only`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflogScope {
    /// What `git rev-list --single-worktree --reflog` reads: this worktree's `HEAD`
    /// reflog and every ref's reflog.
    Current,
    /// Also every other linked worktree's `HEAD` reflog and `HEAD`, and the
    /// main worktree's: commits only a sibling worktree holds are at risk too.
    AllWorktrees,
}

/// One `refs/stash` entry. Index 0 is the newest (`stash@{0}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    pub index: usize,
    pub oid: Oid,
    pub message: String,
    pub time: i64,
}

/// A registered worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// The registry id; `None` for the main worktree.
    pub id: Option<String>,
    /// The work-tree path as recorded (`None` when only the held tree can
    /// say: a standalone repository's own tree).
    pub path: Option<String>,
    pub head: Head,
    pub is_main: bool,
    pub is_current: bool,
    /// The lock reason (empty string when locked without one).
    pub locked: Option<String>,
}

/// A configured remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub urls: Vec<String>,
    pub push_urls: Vec<String>,
    pub fetch: Vec<String>,
}

/// `branch.<name>.remote` and `.merge`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BranchConfig {
    pub remote: Option<String>,
    pub merge: Option<String>,
}

/// What `@{upstream}` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub remote: String,
    pub merge: String,
    /// The local tracking ref the remote's fetch refspecs map `merge` to.
    pub tracking_ref: Option<String>,
    /// Its tip, when the ref exists.
    pub tracking_oid: Option<Oid>,
}

impl Upstream {
    /// `origin/main`, the abbreviated tracking ref, when it exists.
    pub fn short_name(&self) -> Option<&str> {
        self.tracking_oid?;
        self.tracking_ref.as_deref().map(shorten_ref)
    }
}

/// `refs/heads/x` -> `x`, `refs/remotes/o/x` -> `o/x`, `refs/tags/t` -> `t`.
pub fn shorten_ref(r: &str) -> &str {
    for p in ["refs/heads/", "refs/tags/", "refs/remotes/", "refs/"] {
        if let Some(s) = r.strip_prefix(p) {
            return s;
        }
    }
    r
}

impl GitRepo {
    fn refuse_shallow(&self) -> Result<()> {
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
    fn peel(&self, oid: &Oid, b: &Budget) -> Result<Option<Oid>> {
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

    fn set_commits(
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

    fn reach_inner(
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

    /// The worktree registry: the main worktree first, then the linked ones
    /// by id.
    pub fn worktrees(&self) -> Result<Retained<Vec<WorktreeInfo>>> {
        self.worktrees_with(&self.budget())
    }

    fn worktrees_with(&self, b: &Budget) -> Result<Retained<Vec<WorktreeInfo>>> {
        let all = self.refs_store().all(b)?;
        let mut output = b.output();
        let mut out = Buffer::new(b);

        let main_head = match self.common.read("HEAD", 4096, b)? {
            Some(h) => head_from(
                &parse_ref_content("HEAD", &h, Reason::GarbageHead, b)?,
                &all,
                b,
            )?,
            None => return ct(Reason::GarbageHead, "the main HEAD does not exist"),
        };
        let main_path = {
            let t = self.location.common_dir_text.trim_end_matches('/');
            t.strip_suffix("/.git")
                .map(|s| output.string(s))
                .transpose()?
        };
        out.push(WorktreeInfo {
            id: None,
            path: main_path,
            head: output.take(main_head),
            is_main: true,
            is_current: !self.location.linked,
            locked: None,
        })?;

        if let Some(reg) = self.common.sub("worktrees")? {
            let mut entries = reg.list_here(self.limits.max_refs, "worktrees")?;
            entries.sort_unstable_by(|a, c| a.name.cmp(&c.name));
            for e in entries {
                let Some(id) = e.name.to_str() else {
                    return ct(Reason::Worktree, "a non-UTF-8 registry id");
                };
                check_component(id)?;
                if e.kind != EntryKind::Dir {
                    return ct(
                        Reason::Worktree,
                        format!("worktrees/{id} is not a directory"),
                    );
                }
                let Some(d) = reg.sub(id)? else { continue };
                let head = match d.read("HEAD", 4096, b)? {
                    Some(h) => head_from(
                        &parse_ref_content("HEAD", &h, Reason::GarbageHead, b)?,
                        &all,
                        b,
                    )?,
                    None => return ct(Reason::Worktree, format!("worktrees/{id} has no HEAD")),
                };
                let Some(gd) = d.read("gitdir", 4096, b)? else {
                    return ct(Reason::Worktree, format!("worktrees/{id} has no gitdir"));
                };
                let mut gd_memory = b.output();
                let gd = gd_memory.lossy(&gd)?;
                let gd = gd.trim_end_matches(['\n', '\r']);
                let Some(path) = gd.strip_suffix("/.git") else {
                    return ct(
                        Reason::Worktree,
                        format!("worktrees/{id}/gitdir does not end in /.git"),
                    );
                };
                let locked = d
                    .read("locked", 64 << 10, b)?
                    .map(|r| {
                        let mut text = output.lossy(&r)?;
                        text.truncate(text.trim_end().len());
                        Ok(text)
                    })
                    .transpose()?;
                out.push(WorktreeInfo {
                    id: Some(output.string(id)?),
                    path: Some(output.string(path)?),
                    head: output.take(head),
                    is_main: false,
                    is_current: self.location.worktree_id.as_deref() == Some(id),
                    locked,
                })?;
            }
        }
        let out = output.absorb(out.finish());
        Ok(output.finish(out))
    }

    /// The HEAD reflog of a registered worktree (oldest first).
    pub fn worktree_head_reflog(
        &self,
        w: &WorktreeInfo,
    ) -> Result<Option<Retained<Vec<ReflogEntry>>>> {
        let b = self.budget();
        let dir = match &w.id {
            Some(id) => {
                check_component(id)?;
                match self.common.sub_path(&b.text(&["worktrees/", id])?)? {
                    Some(d) => d,
                    None => return Ok(None),
                }
            }
            None => self.common.reopen()?,
        };
        read_reflog(&dir, "HEAD", &b)
    }

    /// Every configured remote.
    pub fn remotes(&self) -> Result<Retained<Vec<Remote>>> {
        self.remotes_with(&self.budget())
    }

    fn remotes_with(&self, b: &Budget) -> Result<Retained<Vec<Remote>>> {
        b.tick()?;
        let mut output = b.output();
        let c = &self.config;
        let mut remotes = output.vec(c.subsections("remote").count())?;
        for name in c.subsections("remote") {
            b.tick()?;
            let mut vals = |key: &str| -> Result<Vec<String>> {
                let mut values = output.vec(
                    c.get_all("remote", Some(name), key)
                        .filter(|e| e.value.is_some())
                        .count(),
                )?;
                for value in c
                    .get_all("remote", Some(name), key)
                    .filter_map(|e| e.value.as_deref())
                {
                    values.push(output.string(value)?);
                }
                Ok(values)
            };
            let urls = vals("url")?;
            let push_urls = vals("pushurl")?;
            let fetch = vals("fetch")?;
            remotes.push(Remote {
                name: output.string(name)?,
                urls,
                push_urls,
                fetch,
            });
        }
        Ok(output.finish(remotes))
    }

    /// `branch.<name>.remote` and `.merge`, as an immutable retained answer.
    pub fn branch_config(&self, branch: &str) -> Result<Retained<BranchConfig>> {
        self.branch_config_with(branch, &self.budget())
    }

    fn branch_config_with(&self, branch: &str, b: &Budget) -> Result<Retained<BranchConfig>> {
        b.tick()?;
        let mut output = b.output();
        let mut get = |key: &str| -> Result<Option<String>> {
            self.config
                .get("branch", Some(branch), key)
                .and_then(|e| e.value.as_deref())
                .map(|v| output.string(v))
                .transpose()
        };
        let remote = get("remote")?;
        let merge = get("merge")?;
        Ok(output.finish(BranchConfig { remote, merge }))
    }

    /// What `branch@{upstream}` names, when the branch is configured with one.
    pub fn upstream(&self, branch: &str) -> Result<Option<Retained<Upstream>>> {
        let b = self.budget();
        let mut output = b.output();
        let config = output.take(self.branch_config_with(branch, &b)?);
        let (Some(remote), Some(merge)) = (config.remote, config.merge) else {
            return Ok(None);
        };
        let tracking_ref = if remote == "." {
            Some(output.string(&merge)?)
        } else {
            let remotes = self.remotes_with(&b)?;
            let mut tracking = None;
            if let Some(r) = remotes.iter().find(|r| r.name == remote) {
                for spec in &r.fetch {
                    if let Some(mapped) = map_refspec(spec, &merge, &b)? {
                        tracking = Some(output.absorb(mapped));
                        break;
                    }
                }
            }
            tracking
        };
        b.tick()?;
        let tracking_oid = match &tracking_ref {
            Some(t) if valid_refname(t) => self.lookup_ref(t, &b)?,
            _ => None,
        };
        Ok(Some(output.finish(Upstream {
            remote,
            merge,
            tracking_ref,
            tracking_oid,
        })))
    }

    /// The raw `HEAD` of this worktree, for callers that want the symbolic
    /// text (`ref: refs/heads/x`).
    pub fn head_is_symbolic(&self) -> Result<bool> {
        let b = self.budget();
        Ok(matches!(
            self.refs_store().read_head_raw(&b)?,
            Raw::Symbolic(_)
        ))
    }
}

/// Map `src` through one fetch refspec (`[+]a/*:b/*` or `a:b`).
fn map_refspec(spec: &str, src: &str, budget: &Budget) -> Result<Option<Charged<String>>> {
    let spec = spec.strip_prefix('+').unwrap_or(spec);
    let Some((from, to)) = spec.split_once(':') else {
        return Ok(None);
    };
    match (from.split_once('*'), to.split_once('*')) {
        (Some((fp, fs)), Some((tp, ts))) => {
            let Some(mid) = src.strip_prefix(fp).and_then(|v| v.strip_suffix(fs)) else {
                return Ok(None);
            };
            Ok(Some(budget.text(&[tp, mid, ts])?))
        }
        (None, None) if from == src => Ok(Some(budget.text(&[to])?)),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refspec_mapping() {
        let b = Budget::new(&crate::Limits::default());
        for (spec, source, expected) in [
            (
                "+refs/heads/*:refs/remotes/origin/*",
                "refs/heads/main",
                Some("refs/remotes/origin/main"),
            ),
            (
                "refs/heads/main:refs/remotes/o/m",
                "refs/heads/main",
                Some("refs/remotes/o/m"),
            ),
            ("refs/heads/a:refs/remotes/o/a", "refs/heads/b", None),
            ("+refs/heads/*:refs/remotes/o/*", "refs/tags/x", None),
        ] {
            let mapped = map_refspec(spec, source, &b).unwrap();
            assert_eq!(mapped.as_ref().map(|s| s.as_str()), expected);
        }
    }

    #[test]
    fn short_names() {
        assert_eq!(shorten_ref("refs/heads/a/b"), "a/b");
        assert_eq!(shorten_ref("refs/remotes/origin/main"), "origin/main");
        assert_eq!(shorten_ref("refs/tags/v1"), "v1");
        assert_eq!(shorten_ref("refs/stash"), "stash");
    }
}
