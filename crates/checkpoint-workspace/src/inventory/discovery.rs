//! Compare committed trees in bounded local batches. These hints never enter
//! the selection, eligibility or consent code paths.
use super::{evidence, Project};
use std::collections::{BTreeMap, BTreeSet};

const FORMAT: &str = "--format=%H%x20%T";

pub(super) fn oid(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn pairs(out: &[u8]) -> impl Iterator<Item = (&str, &str)> {
    std::str::from_utf8(out)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(commit, tree)| oid(commit) && oid(tree) && commit.len() == tree.len())
}

#[derive(Default)]
pub struct Snapshots {
    // One entry per distinct linked head. Repeated heads count separately.
    trees: BTreeMap<String, String>,
    counts: BTreeMap<String, usize>,
    main: BTreeMap<String, String>,
    default: Option<DefaultBranch>,
}

struct DefaultBranch {
    name: String,
    tip: String,
    ancestors: BTreeSet<String>,
    trees: BTreeMap<String, String>,
}

pub struct Comparison<'a> {
    pub name: &'a str,
    pub tip: &'a str,
    pub ancestor: bool,
    pub matching_commit: Option<&'a str>,
}

// Read both fields together. Never guess main/master, fetch a remote,
// or use a ref name from the checkout as a command argument.
pub(super) fn origin_default(project: &Project) -> Result<Option<(String, String)>, String> {
    let out = evidence::run(
        &project.dir,
        &[
            "for-each-ref",
            "--format=%(symref) %(objectname)",
            "refs/remotes/origin/HEAD",
        ],
    )?;
    if out.is_empty() {
        return Ok(None);
    }
    let invalid = "invalid local origin/HEAD";
    let (name, tip) = std::str::from_utf8(&out)
        .map_err(|_| invalid)?
        .trim_end()
        .split_once(' ')
        .ok_or(invalid)?;
    let name = name.strip_prefix("refs/remotes/").ok_or(invalid)?;
    if !name.starts_with("origin/") || name.chars().any(char::is_control) || !oid(tip) {
        return Err(invalid.into());
    }
    Ok(Some((name.into(), tip.into())))
}

impl DefaultBranch {
    fn read(project: &Project, heads: &BTreeSet<&str>, (name, tip): (String, String)) -> Self {
        let ancestors = evidence::run(&project.dir, &["rev-list", "-n", "65536", &tip, "--"])
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
            .lines()
            .filter(|h| heads.contains(h))
            .map(str::to_owned)
            .collect();
        Self {
            name,
            tip,
            ancestors,
            trees: BTreeMap::new(),
        }
    }
}

impl Snapshots {
    /// A missing comparison means unavailable evidence, never a negative proof.
    pub fn read(project: &Project, heads: &[&str]) -> Self {
        Self::read_at(
            project,
            heads,
            "HEAD",
            origin_default(project).ok().flatten(),
        )
    }

    // Live review already resolved the refs. Keep history and tree
    // comparisons on the same tips if a branch moves during inspection.
    pub(super) fn read_at(
        project: &Project,
        heads: &[&str],
        primary: &str,
        default: Option<(String, String)>,
    ) -> Self {
        let mut result = Self::default();
        let valid: BTreeSet<_> = heads.iter().copied().filter(|s| oid(s)).collect();
        if valid.is_empty() {
            return result;
        }
        let log = [
            "log",
            "--no-show-signature",
            "--no-notes",
            "--no-decorate",
            "--no-patch",
            "--no-color",
            FORMAT,
        ];
        let history = |tip: &str, trees: &mut BTreeMap<String, String>| {
            let args = [log.as_slice(), &["-n", "2048", "--first-parent", tip, "--"]].concat();
            if let Ok(out) = evidence::run(&project.dir, &args) {
                for (commit, tree) in pairs(&out) {
                    trees
                        .entry(tree.to_owned())
                        .or_insert_with(|| commit.to_owned());
                }
            }
        };
        history(primary, &mut result.main);
        result.default = default.map(|d| DefaultBranch::read(project, &valid, d));
        if let Some(branch) = &mut result.default {
            history(&branch.tip, &mut branch.trees);
        }
        let valid: Vec<_> = valid.into_iter().collect();
        for batch in valid.chunks(128) {
            let args = [log.as_slice(), &["--no-walk=unsorted"], batch, &["--"]].concat();
            if let Ok(out) = evidence::run(&project.dir, &args) {
                for (commit, tree) in pairs(&out) {
                    result.trees.insert(commit.to_owned(), tree.to_owned());
                }
            }
        }
        for &head in heads {
            if let Some(tree) = result.trees.get(head) {
                *result.counts.entry(tree.clone()).or_default() += 1;
            }
        }
        result
    }

    /// Positive evidence only. Both walks are bounded and the ref can be stale.
    pub fn default_branch(&self, head: &str) -> Option<Comparison<'_>> {
        let branch = self.default.as_ref()?;
        Some(Comparison {
            name: &branch.name,
            tip: &branch.tip,
            ancestor: branch.ancestors.contains(head),
            matching_commit: branch.trees.get(self.trees.get(head)?).map(String::as_str),
        })
    }

    /// Tree ID, number of other checkouts and matching mainline commit.
    pub fn get(&self, head: &str) -> Option<(&str, usize, Option<&str>)> {
        let tree = self.trees.get(head)?;
        Some((
            tree,
            self.counts.get(tree)?.saturating_sub(1),
            self.main.get(tree).map(String::as_str),
        ))
    }
}
