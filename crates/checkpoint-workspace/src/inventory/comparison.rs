//! Live, advisory evidence only. A commit can be exclusive to a linked
//! checkout here and still be reachable via other refs or a squash merge.
use super::{
    discovery::{oid, origin_default, Snapshots},
    evidence, Project,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const LIMIT: usize = 128;

#[derive(Clone, Default, Debug)]
pub struct Changes {
    pub paths: Vec<(&'static str, String)>,
    pub partial: bool,
    bytes: usize,
}

impl Changes {
    pub(super) fn add(&mut self, kind: &'static str, path: &str) {
        if self.paths.len() >= LIMIT || self.bytes + path.len() > 32 * 1024 {
            self.partial = true;
        } else {
            self.bytes += path.len();
            self.paths.push((kind, path.into()));
        }
    }

    // Porcelain v2 with -z and --no-renames. Keep both sides when a
    // staged edit is followed by a second edit of the same file.
    pub(super) fn tracked(&mut self, status: &[u8], count: usize) {
        let Ok(text) = std::str::from_utf8(status) else {
            self.partial = true;
            return;
        };
        let mut seen = 0;
        for record in text.split_terminator('\0').filter(|s| !s.starts_with("# ")) {
            let conflict = record.starts_with("u ");
            let mut fields = record.splitn(if conflict { 11 } else { 9 }, ' ');
            let _ = fields.next();
            let xy = fields.next().unwrap_or_default().as_bytes();
            let Some(path) = fields.nth(if conflict { 8 } else { 6 }) else {
                self.partial = true;
                continue;
            };
            seen += 1;
            if conflict {
                self.add("conflict", path);
            } else if let [x, y] = xy {
                if *x != b'.' {
                    self.add("staged", path);
                }
                if *y != b'.' {
                    self.add(if *y == b'D' { "deleted" } else { "modified" }, path);
                }
            } else {
                self.partial = true;
            }
        }
        self.partial |= seen != count;
    }
}

#[derive(Default)]
pub struct Difference {
    pub commits: Vec<String>,
    pub truncated: bool,
    pub branch_paths: Option<Changes>,
    pub fork: Option<String>,
    /// Only measured for a complete, non-empty list of branch changes.
    pub changed_paths_match_tip: Option<bool>,
}

pub struct Comparison {
    pub primary: String,
    pub default: Option<String>,
    pub default_name: Option<String>,
    pub primary_vs_default: Option<(u64, u64)>,
    pub snapshots: Snapshots,
    pub differences: BTreeMap<String, Difference>,
}

// Mark every commit reachable from multiple tips as shared. Children precede
// parents, so a single walk suffices even for hundreds of linked checkouts.
fn mark<'a>(owners: &mut BTreeMap<&'a str, Option<&'a str>>, id: &'a str, tip: Option<&'a str>) {
    owners
        .entry(id)
        .and_modify(|owner| {
            if *owner != tip {
                *owner = None;
            }
        })
        .or_insert(tip);
}

pub fn compare(project: &Project, heads: &[&str]) -> Option<Comparison> {
    let run = |args: &[&str]| String::from_utf8(evidence::run(&project.dir, args).ok()?).ok();
    let tips: BTreeSet<_> = heads.iter().copied().collect();
    if tips.len() > 1024
        || !tips.iter().all(|s| oid(s))
        || run(&["rev-parse", "--is-shallow-repository"])?.trim() != "false"
    {
        return None;
    }
    let primary = run(&["rev-parse", "--verify", "HEAD"])?.trim().to_owned();
    if !oid(&primary) {
        return None;
    }
    let origin = origin_default(project).ok()?;
    let snapshots = Snapshots::read_at(project, heads, &primary, origin.clone());
    let (default_name, default) = origin.unzip();
    let primary_vs_default = default.as_deref().and_then(|tip| {
        if tip == primary {
            return Some((0, 0));
        }
        let range = format!("{primary}...{tip}");
        let out = run(&[
            "rev-list",
            "--count",
            "--left-right",
            "--max-count=65537",
            &range,
            "--",
        ])?;
        let (ahead, behind) = out.trim().split_once('\t')?;
        let ahead = ahead.parse::<u64>().ok()?;
        let behind = behind.parse::<u64>().ok()?;
        (ahead.checked_add(behind)? <= 65536).then_some((ahead, behind))
    });
    if heads.is_empty() {
        return Some(Comparison {
            primary,
            default,
            default_name,
            primary_vs_default,
            snapshots,
            differences: BTreeMap::new(),
        });
    }
    let mut differences = BTreeMap::<String, Difference>::new();
    let mut owners = BTreeMap::new();
    for &head in heads {
        // Repeated tips have multiple owners even before history traversal.
        owners
            .entry(head)
            .and_modify(|o| *o = None)
            .or_insert(Some(head));
        differences.entry(head.to_owned()).or_default();
    }
    let mut args = vec!["rev-list", "--topo-order", "--parents", "--max-count=65537"];
    args.extend(tips);
    args.extend(["--not", primary.as_str()]);
    args.extend(default.as_deref());
    args.push("--");
    let graph = run(&args)?;
    for (i, line) in graph.lines().enumerate() {
        if i >= 65536 {
            return None;
        }
        let mut fields = line.split_ascii_whitespace();
        let id = fields.next()?;
        let owner = owners.remove(id)?;
        if let Some(tip) = owner {
            let item = differences.get_mut(tip)?;
            if item.commits.len() < LIMIT {
                item.commits.push(id.to_owned());
            } else {
                item.truncated = true;
            }
        }
        for parent in fields {
            if !oid(parent) {
                return None;
            }
            mark(&mut owners, parent, owner);
        }
    }
    let base = default.as_deref().unwrap_or(&primary);
    for (head, diff) in &mut differences {
        // A positive hit in the bounded history already proves which
        // merge base to use. A miss must still ask Git.
        if head == base || snapshots.default_branch(head).is_some_and(|d| d.ancestor) {
            diff.fork = Some(head.clone());
            diff.branch_paths = Some(Changes::default());
            continue;
        }
        if let Some((fork, changes)) = branch_paths(project, base, head) {
            if !changes.partial && !changes.paths.is_empty() {
                diff.changed_paths_match_tip = if fork == base {
                    Some(false)
                } else {
                    paths_match(project, base, head, &changes)
                };
            }
            diff.fork = Some(fork);
            diff.branch_paths = Some(changes);
        }
    }
    Some(Comparison {
        primary,
        default,
        default_name,
        primary_vs_default,
        snapshots,
        differences,
    })
}

fn branch_paths(project: &Project, base: &str, head: &str) -> Option<(String, Changes)> {
    let out = evidence::run(&project.dir, &["merge-base", "--all", base, head]).ok()?;
    let fork = std::str::from_utf8(&out).ok()?.trim();
    if !oid(fork) {
        return None;
    }
    let mut result = Changes::default();
    if fork == head {
        return Some((fork.to_owned(), result));
    }
    let out = evidence::run(
        &project.dir,
        &[
            "diff-tree",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=none",
            "--no-commit-id",
            "--name-status",
            "-r",
            "-z",
            fork,
            head,
            "--",
        ],
    )
    .ok()?;
    let mut fields = std::str::from_utf8(&out).ok()?.split_terminator('\0');
    while let Some(kind) = fields.next() {
        let kind = match kind {
            "M" => "modified",
            "A" => "added",
            "D" => "deleted",
            "T" => "type_changed",
            _ => return None,
        };
        result.add(kind, fields.next()?);
    }
    Some((fork.to_owned(), result))
}

// A squash can carry every changed path without ever reproducing the whole
// topic tree. Compare both tips, including mode changes, deletions and type
// changes. Keep names out of argv and avoid Git pathspec interpretation.
fn paths_match(project: &Project, base: &str, head: &str, changes: &Changes) -> Option<bool> {
    let out = evidence::run(
        &project.dir,
        &[
            "diff-tree",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=none",
            "--no-commit-id",
            "--name-only",
            "-r",
            "-z",
            head,
            base,
            "--",
        ],
    )
    .ok()?;
    let paths = changes
        .paths
        .iter()
        .map(|(_, name)| Path::new(name))
        .collect::<BTreeSet<_>>();
    // File-to-directory transitions can appear as changes to different
    // path names. Reject differences at a parent or below a removed path.
    let parents = paths
        .iter()
        .flat_map(|p| p.ancestors().skip(1))
        .collect::<BTreeSet<_>>();
    for name in std::str::from_utf8(&out).ok()?.split_terminator('\0') {
        let path = Path::new(name);
        if parents.contains(path) || path.ancestors().any(|p| paths.contains(p)) {
            return Some(false);
        }
    }
    Some(true)
}
