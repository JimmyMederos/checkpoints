//! Registered worktrees, remotes and branch/upstream configuration.

use super::{BranchConfig, Remote, Upstream, WorktreeInfo};
use crate::budget::Budget;
use crate::error::{ct, Reason, Result};
use crate::fsio::check_component;
use crate::refs::{head_from, parse_ref_content, valid_refname};
use crate::repo::GitRepo;
use crate::retained::{Buffer, Charged, Retained};
use checkpoint_fs::backend::EntryKind;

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
    /// The worktree registry: the main worktree first, then the linked ones
    /// by id.
    pub fn worktrees(&self) -> Result<Retained<Vec<WorktreeInfo>>> {
        self.worktrees_with(&self.budget())
    }

    pub(super) fn worktrees_with(&self, b: &Budget) -> Result<Retained<Vec<WorktreeInfo>>> {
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
