//! Refs: `HEAD`, loose refs under `refs/`, and `packed-refs`.
//!
//! Anything that is not exactly git's own output (a ref file that is neither
//! a 40-hex id nor `ref: refs/...`, a bad ref name, a malformed packed-refs
//! line) is a refusal. Files-backend only: `reftable` is refused at open.

use std::collections::BTreeMap;

use checkpoint_fs::backend::EntryKind;

use crate::budget::Budget;
use crate::error::{ct, CannotTell, Reason, Result};
use crate::fsio::Dir;
use crate::hash::Oid;
use crate::retained::{Buffer, Output, Retained};

/// A ref with the object it finally points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ref {
    /// Full name, `refs/heads/main`.
    pub name: String,
    /// The object id (after following symbolic refs).
    pub oid: Oid,
    /// For a symbolic ref, the ref it names (one step).
    pub symref: Option<String>,
}

/// Every ref visible from one worktree, sorted by name.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefList {
    pub refs: Vec<Ref>,
    /// Symbolic refs whose target does not exist. git ignores these (with a
    /// warning); they are listed so a caller can see them.
    pub dangling_symrefs: Vec<String>,
}

impl RefList {
    pub fn get(&self, name: &str) -> Option<&Ref> {
        self.refs
            .binary_search_by(|r| r.name.as_str().cmp(name))
            .ok()
            .map(|i| &self.refs[i])
    }

    /// Refs whose name starts with `prefix` (e.g. `refs/remotes/`).
    pub fn with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a Ref> + 'a {
        self.refs.iter().filter(move |r| r.name.starts_with(prefix))
    }
}

/// What `HEAD` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// The commit `HEAD` resolves to; `None` when unborn.
    pub oid: Option<Oid>,
    /// The branch name without `refs/heads/`, when `HEAD` names a branch.
    pub branch: Option<String>,
    /// The ref `HEAD` names (`refs/heads/main`), attached or not.
    pub symref: Option<String>,
    /// `HEAD` holds an object id.
    pub detached: bool,
    /// `HEAD` names a ref that does not exist yet.
    pub unborn: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Raw {
    Direct(Oid),
    Symbolic(Retained<String>),
}

/// git's `check_refname_format` for names under `refs/`.
pub(crate) fn valid_refname(n: &str) -> bool {
    if n.is_empty()
        || n.ends_with('/')
        || n.ends_with('.')
        || n.contains("..")
        || n.contains("@{")
        || n == "@"
        || n.contains("//")
    {
        return false;
    }
    if n.chars().any(|c| {
        (c as u32) < 0x20
            || c as u32 == 0x7f
            || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return false;
    }
    n.split('/')
        .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

fn bad_ref(name: &str, why: &str) -> CannotTell {
    CannotTell::new(Reason::BadRef, format!("{name}: {why}"))
}

pub(crate) fn parse_ref_content(
    name: &str,
    bytes: &[u8],
    reason: Reason,
    budget: &Budget,
) -> Result<Raw> {
    let bad = |why: &str| CannotTell::new(reason, format!("{name}: {why}"));
    let s = std::str::from_utf8(bytes).map_err(|_| bad("not UTF-8"))?;
    let t = s.trim_end_matches(['\n', '\r', ' ', '\t']);
    if let Some(target) = t.strip_prefix("ref:") {
        let target = target.trim_start_matches([' ', '\t']);
        if !target.starts_with("refs/") || !valid_refname(target) {
            return Err(bad(
                "a symbolic ref to something that is not a valid ref name",
            ));
        }
        let mut output = budget.output();
        let text = output.string(target)?;
        return Ok(Raw::Symbolic(output.finish(text)));
    }
    match Oid::from_hex(t.as_bytes()) {
        Some(o) => Ok(Raw::Direct(o)),
        None => Err(bad("neither an object id nor `ref: <name>`")),
    }
}

pub(crate) struct Refs<'a> {
    /// The directory holding `refs/`, `packed-refs`.
    pub common: &'a Dir,
    /// The worktree's own git dir (`== common` for a standalone repository).
    pub git_dir: &'a Dir,
    pub linked: bool,
}

const MAX_REF_DEPTH: usize = 5;

impl Refs<'_> {
    /// `HEAD`, as written.
    pub fn read_head_raw(&self, budget: &Budget) -> Result<Raw> {
        let Some(b) = self.git_dir.read("HEAD", 4096, budget)? else {
            return ct(Reason::GarbageHead, "HEAD does not exist");
        };
        parse_ref_content("HEAD", &b, Reason::GarbageHead, budget)
    }

    pub fn packed(&self, budget: &Budget) -> Result<Retained<BTreeMap<String, Oid>>> {
        let mut output = budget.output();
        let mut m = BTreeMap::new();
        let Some(b) = self.common.read("packed-refs", 512 << 20, budget)? else {
            return Ok(output.finish(m));
        };
        let bad = |why: String| CannotTell::new(Reason::BadPackedRefs, why);
        let text = std::str::from_utf8(&b).map_err(|_| bad("not UTF-8".into()))?;
        let mut last_was_ref = false;
        let mut sorted = false;
        for (n, line) in text.split_terminator('\n').enumerate() {
            if n % 4096 == 0 {
                budget.tick()?;
            }
            if let Some(h) = line.strip_prefix('#') {
                if n == 0 {
                    sorted = h.contains(" sorted");
                }
                continue;
            }
            if let Some(p) = line.strip_prefix('^') {
                if !last_was_ref || Oid::from_hex(p.as_bytes()).is_none() {
                    return Err(bad(format!("line {}: a stray or bad peeled line", n + 1)));
                }
                last_was_ref = false;
                continue;
            }
            let Some((o, name)) = line.split_once(' ') else {
                return Err(bad(format!("line {}: no space", n + 1)));
            };
            let oid = Oid::from_hex(o.as_bytes())
                .ok_or_else(|| bad(format!("line {}: bad id", n + 1)))?;
            if !name.starts_with("refs/") || !valid_refname(name) {
                return Err(bad(format!("line {}: bad ref name {name:?}", n + 1)));
            }
            if m.len() as u64 >= budget.limits.max_refs {
                return ct(Reason::BudgetCount, "too many packed refs");
            }
            if let Some((last, _)) = m.iter().next_back() {
                if sorted && last.as_str() >= name {
                    return Err(bad(format!(
                        "line {}: out of order despite `sorted`",
                        n + 1
                    )));
                }
            }
            output.admit(std::mem::size_of::<(String, Oid)>() as u64)?;
            let name_copy = output.string(name)?;
            if m.insert(name_copy, oid).is_some() {
                return Err(bad(format!("line {}: {name} appears twice", n + 1)));
            }
            last_was_ref = true;
        }
        Ok(output.finish(m))
    }

    fn walk_loose(
        &self,
        dir: &Dir,
        prefix: &str,
        budget: &Budget,
        out: &mut BTreeMap<String, Raw>,
        output: &mut Output,
        only_per_worktree: bool,
    ) -> Result<()> {
        // Iterative so a directory chain cannot overflow the stack.
        let mut stack = Buffer::new(budget);
        stack.push((budget.text(&[prefix])?, dir.reopen()?))?;
        while let Some((pre, d)) = stack.pop() {
            budget.tick()?;
            let entries = d.list_here(budget.limits.max_refs, &pre)?;
            for e in entries {
                let Some(n) = e.name.to_str() else {
                    return Err(bad_ref(&pre, "a non-UTF-8 name"));
                };
                let full = budget.text(&[&pre, n])?;
                if n.ends_with(".lock") {
                    continue;
                }
                match e.kind {
                    EntryKind::Dir => {
                        if only_per_worktree
                            && pre == "refs/"
                            && !matches!(n, "bisect" | "worktree" | "rewritten")
                        {
                            continue;
                        }
                        let Some(sub) = d.sub(n)? else { continue };
                        stack.push((budget.text(&[&full, "/"])?, sub))?;
                    }
                    EntryKind::File => {
                        if only_per_worktree
                            && !full.starts_with("refs/bisect/")
                            && !full.starts_with("refs/worktree/")
                            && !full.starts_with("refs/rewritten/")
                        {
                            continue;
                        }
                        if !valid_refname(&full) {
                            return Err(bad_ref(&full, "not a valid ref name"));
                        }
                        let Some(b) = d.read(n, 4096, budget)? else {
                            continue; // vanished while listing
                        };
                        let raw = parse_ref_content(&full, &b, Reason::BadRef, budget)?;
                        if out.len() as u64 >= budget.limits.max_refs {
                            return ct(Reason::BudgetCount, "too many refs");
                        }
                        output.admit(std::mem::size_of::<(String, Raw)>() as u64)?;
                        out.insert(output.absorb(full), raw);
                    }
                    _ => return Err(bad_ref(&full, "is a symlink or special file")),
                }
            }
        }
        Ok(())
    }

    /// Loose and packed refs (loose wins), symbolic refs resolved.
    pub fn all(&self, budget: &Budget) -> Result<Retained<RefList>> {
        let mut raw_memory = budget.output();
        let mut raw: BTreeMap<String, Raw> = BTreeMap::new();
        let packed = self.packed(budget)?;
        for (name, oid) in packed.iter() {
            raw_memory.admit(std::mem::size_of::<(String, Raw)>() as u64)?;
            raw.insert(raw_memory.string(name)?, Raw::Direct(*oid));
        }
        if let Some(refs) = self.common.sub("refs")? {
            self.walk_loose(&refs, "refs/", budget, &mut raw, &mut raw_memory, false)?;
        }
        if self.linked {
            if let Some(refs) = self.git_dir.sub("refs")? {
                self.walk_loose(&refs, "refs/", budget, &mut raw, &mut raw_memory, true)?;
            }
        }
        let mut output = budget.output();
        let mut list = RefList {
            refs: output.vec(raw.len())?,
            dangling_symrefs: output.vec(raw.len())?,
        };
        for (name, r) in &raw {
            let (oid, symref) = match r {
                Raw::Direct(o) => (Some(*o), None),
                Raw::Symbolic(t) => (resolve_in(&raw, t)?, Some(t.as_str())),
            };
            if let Some(oid) = oid {
                list.refs.push(Ref {
                    name: output.string(name)?,
                    oid,
                    symref: symref.map(|s| output.string(s)).transpose()?,
                });
            } else {
                list.dangling_symrefs.push(output.string(name)?);
            }
        }
        Ok(output.finish(list))
    }

    /// Resolve `HEAD` into the public form.
    pub fn head(&self, budget: &Budget) -> Result<Retained<Head>> {
        let raw = self.read_head_raw(budget)?;
        let all = match &raw {
            Raw::Symbolic(_) => self.all(budget)?,
            Raw::Direct(_) => budget.output().finish(RefList::default()),
        };
        head_from(&raw, &all, budget)
    }
}

/// Build a separate immutable answer; raw refs remain temporary owners.
pub(crate) fn head_from(raw: &Raw, all: &RefList, budget: &Budget) -> Result<Retained<Head>> {
    let mut output = budget.output();
    let head = match raw {
        Raw::Direct(o) => Head {
            oid: Some(*o),
            branch: None,
            symref: None,
            detached: true,
            unborn: false,
        },
        Raw::Symbolic(t) => {
            let oid = all.get(t).map(|r| r.oid);
            Head {
                oid,
                branch: t
                    .strip_prefix("refs/heads/")
                    .map(|s| output.string(s))
                    .transpose()?,
                unborn: oid.is_none(),
                symref: Some(output.string(t)?),
                detached: false,
            }
        }
    };
    Ok(output.finish(head))
}

fn resolve_in(raw: &BTreeMap<String, Raw>, start: &str) -> Result<Option<Oid>> {
    let mut cur = start;
    for _ in 0..MAX_REF_DEPTH {
        match raw.get(cur) {
            None => return Ok(None),
            Some(Raw::Direct(o)) => return Ok(Some(*o)),
            Some(Raw::Symbolic(t)) => cur = t,
        }
    }
    ct(
        Reason::Cycle,
        format!("symbolic refs from {start} nest too deep or loop"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_names() {
        for ok in [
            "refs/heads/main",
            "refs/tags/v1.0",
            "refs/remotes/o/a/b",
            "refs/heads/a@b",
        ] {
            assert!(valid_refname(ok), "{ok}");
        }
        for bad in [
            "refs/heads/a..b",
            "refs/heads/.x",
            "refs/heads/x.lock",
            "refs/heads/x/",
            "refs/heads/a b",
            "refs/heads/a~1",
            "refs/heads/a^",
            "refs/heads/a:b",
            "refs/heads/a?",
            "refs/heads/a*",
            "refs/heads/a[",
            "refs/heads/a\\b",
            "refs/heads/@{x",
            "refs/heads//x",
            "refs/heads/x.",
            "refs/heads/a\x01",
            "",
        ] {
            assert!(!valid_refname(bad), "{bad:?}");
        }
    }

    #[test]
    fn ref_contents() {
        let h = "ab".repeat(20);
        assert_eq!(
            parse_ref_content(
                "x",
                format!("{h}\n").as_bytes(),
                Reason::BadRef,
                &Budget::new(&crate::Limits::default())
            )
            .unwrap(),
            Raw::Direct(Oid::from_hex(h.as_bytes()).unwrap())
        );
        assert_eq!(
            parse_ref_content(
                "x",
                b"ref: refs/heads/main\n",
                Reason::BadRef,
                &Budget::new(&crate::Limits::default())
            )
            .unwrap(),
            parse_ref_content(
                "x",
                b"ref: refs/heads/main",
                Reason::BadRef,
                &Budget::new(&crate::Limits::default())
            )
            .unwrap()
        );
        for bad in [
            &b""[..],
            b"garbage\n",
            b"ref: HEAD\n",
            b"ref: refs/heads/a..b\n",
            b"ab\n",
            b"ref:\n",
            b"\xff\xfe",
        ] {
            assert!(
                parse_ref_content(
                    "x",
                    bad,
                    Reason::GarbageHead,
                    &Budget::new(&crate::Limits::default())
                )
                .is_err(),
                "{bad:?}"
            );
        }
        let h41 = format!("{h}0\n");
        assert!(parse_ref_content(
            "x",
            h41.as_bytes(),
            Reason::BadRef,
            &Budget::new(&crate::Limits::default())
        )
        .is_err());
    }

    #[test]
    fn symref_loops_and_dangling() {
        let mut raw = BTreeMap::new();
        raw.insert(
            "refs/a".to_string(),
            parse_ref_content(
                "x",
                b"ref: refs/b",
                Reason::BadRef,
                &Budget::new(&crate::Limits::default()),
            )
            .unwrap(),
        );
        raw.insert(
            "refs/b".to_string(),
            parse_ref_content(
                "x",
                b"ref: refs/a",
                Reason::BadRef,
                &Budget::new(&crate::Limits::default()),
            )
            .unwrap(),
        );
        assert_eq!(
            resolve_in(&raw, "refs/a").unwrap_err().reason,
            Reason::Cycle
        );
        raw.insert(
            "refs/c".to_string(),
            parse_ref_content(
                "x",
                b"ref: refs/missing",
                Reason::BadRef,
                &Budget::new(&crate::Limits::default()),
            )
            .unwrap(),
        );
        assert_eq!(resolve_in(&raw, "refs/c").unwrap(), None);
    }
}
