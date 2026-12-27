//! Compare committed trees in bounded local batches. These hints never enter
//! the selection, eligibility or consent code paths.
use super::{evidence, Project};
use std::collections::{BTreeMap, BTreeSet};

const FORMAT: &str = "--format=%H%x20%T";

fn oid(text: &str) -> bool {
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
}

impl Snapshots {
    /// A missing comparison means unavailable evidence, never a negative proof.
    pub fn read(project: &Project, heads: &[&str]) -> Self {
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
        let args = [
            log.as_slice(),
            &["-n", "2048", "--first-parent", "HEAD", "--"],
        ]
        .concat();
        if let Ok(out) = evidence::run(&project.dir, &args) {
            for (commit, tree) in pairs(&out) {
                result
                    .main
                    .entry(tree.to_owned())
                    .or_insert_with(|| commit.to_owned());
            }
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
