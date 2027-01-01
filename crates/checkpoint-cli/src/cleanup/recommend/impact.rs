//! Narrow the suggestion set before pricing. All costs describe this exact
//! subset. Estimates can exclude an action but never grant permission.
use super::*;
use checkpoint_fs::{HandleIdentity, PlatformRootedDir};
use checkpoint_workspace::reclaim;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use view::number;

pub(super) struct Scope<'a> {
    pub drive: Option<u64>,
    only: BTreeSet<&'a str>,
    pub(super) estimate: bool,
}

impl<'a> Scope<'a> {
    pub fn parse(p: &'a ParsedArgs) -> Result<Self, CliError> {
        let mut only = BTreeSet::new();
        if let Some(ids) = p.flag("only") {
            for id in ids.split(',') {
                if !valid_selection(id) || !only.insert(id) {
                    return Err(error(
                        "cli/usage",
                        "--only needs distinct comma-separated tree IDs from cleanup recommend",
                    ));
                }
            }
        }
        let drive = p
            .flag("drive")
            .map(|path| {
                std::fs::metadata(path).map(|m| m.dev()).map_err(|_| {
                    error(
                        "cleanup/drive",
                        "--drive needs an existing path on the desired filesystem",
                    )
                })
            })
            .transpose()?;
        Ok(Self {
            drive,
            only,
            estimate: p.flag_bool("estimate"),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Archive { gzip: Option<u64> },
    Quarantine { first: bool },
}
pub(super) struct Candidate<'a> {
    pub row: &'a Row,
    pub facts: &'a inventory::Facts,
    pub id: &'a str,
    pub action: Action,
    pub destination: u64,
}

impl Candidate<'_> {
    fn rank(&self) -> (bool, u64) {
        match self.action {
            Action::Archive { gzip } => (
                true,
                self.row
                    .archive_bytes()
                    .saturating_sub(if self.destination == self.facts.device {
                        gzip.unwrap_or_default()
                    } else {
                        0
                    }),
            ),
            Action::Quarantine { .. } => (false, self.facts.allocated_bytes),
        }
    }
}

fn store(repo: &plan::Repo) -> Result<(HandleIdentity, bool), CliError> {
    let root = PlatformRootedDir::open(&repo.project.dir)?;
    if !repo.store_exists {
        return Ok((root.identity(), true));
    }
    let store = root.open_child_root(DEFAULT_STORE_DIR)?;
    let first = reclaim::require_project_head(&repo.project.dir.join(DEFAULT_STORE_DIR)).is_err();
    Ok((store.identity(), first))
}

fn archive_device(repo: &plan::Repo) -> Result<u64, CliError> {
    let path = archive::directory(&repo.project)
        .ok_or_else(|| error("cleanup/archive", "no archive directory"))?;
    for p in path.ancestors() {
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => return Ok(m.dev()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            _ => break,
        }
    }
    Err(error(
        "cleanup/archive",
        "cannot determine the archive device",
    ))
}

enum Price {
    Known(u64),
    OverBudget,
    InsufficientCompression,
}

const GZIP_BUDGET: u64 = 2 << 30;

fn reserve(remaining: &mut u64, size: u64) -> bool {
    let Some(left) = remaining.checked_sub(size) else {
        return false;
    };
    *remaining = left;
    true
}

fn estimate(row: &Row, facts: &inventory::Facts, remaining: &mut u64) -> Result<Price, CliError> {
    // Reserve a whole tree before reading. A large row must not prevent a
    // later smaller one from using the rest of the budget.
    if !reserve(remaining, facts.binaries.iter().map(|f| f.size).sum()) {
        return Ok(Price::OverBudget);
    }
    let path = Path::new(&row.path);
    let mut root = PlatformRootedDir::open(path)?;
    root.refuse_mount_crossing();
    if root.identity().device != facts.device || root.identity().inode != u128::from(facts.inode) {
        return Err(error(
            "cleanup/changed",
            "worktree moved before compression estimate",
        ));
    }
    let mut total = 0;
    for file in &facts.binaries {
        let Some(size) = file.estimate_gzip(&root).map_err(|e| {
            error(
                "cleanup/estimate",
                format!(
                    "Could not price {:?} in {:?}. {}",
                    file.path, row.path, e.message
                ),
            )
        })?
        else {
            root.assert_path_binding(path)?;
            return Ok(Price::InsufficientCompression);
        };
        // Model per-file rounding. Actual block size and metadata can differ.
        total += size.div_ceil(4096) * 4096;
    }
    root.assert_path_binding(path)?;
    Ok(Price::Known(total))
}

pub(super) struct Selection<'a> {
    pub candidates: Vec<Candidate<'a>>,
    pub filesystems: Value,
    pub overview: Vec<String>,
    pub exclusions: Vec<Value>,
}

pub(super) fn select<'a>(plan: &'a Plan, scope: &Scope<'_>) -> Result<Selection<'a>, CliError> {
    let mut exclusions = Vec::new();
    let mut lines = Vec::new();
    let mut candidates = Vec::new();
    let mut stores = vec![None; plan.projects.len()];
    let mut batch = BTreeSet::new();
    let mut remaining = GZIP_BUDGET;
    let mut found = BTreeSet::new();
    for (index, row) in plan.rows.iter().enumerate() {
        let (Some(id), Some(f)) = (&row.selection, &row.facts) else {
            continue;
        };
        if scope.drive.is_some_and(|device| device != f.device)
            || (!scope.only.is_empty() && !scope.only.contains(id.as_str()))
        {
            continue;
        }
        let project = &plan.projects[row.project];
        let (destination, action) = if f.binaries.is_empty() {
            if batch::exception(row).is_some() {
                continue;
            }
            let (handle, first) = match stores[row.project] {
                Some(info) => info,
                None => {
                    let info = store(project)?;
                    stores[row.project] = Some(info);
                    info
                }
            };
            batch.insert(index);
            (handle.device, Action::Quarantine { first })
        } else {
            if f.changes.partial
                || !f.changes.paths.is_empty()
                || f.modified != 0
                || f.ignored != 0
                || f.untracked != 0
                || row.signals.pulls.iter().any(|(_, state)| state == "OPEN")
            {
                continue;
            }
            let gzip = if scope.estimate {
                match estimate(row, f, &mut remaining)? {
                    Price::Known(size) => Some(size),
                    Price::OverBudget => {
                        lines.push(format!("{id}  ·  Unknown cost. The 2 GiB compression budget cannot cover this whole tree."));
                        None
                    }
                    Price::InsufficientCompression => {
                        let reason = format!("{id}  ·  Not selected. An artifact in {:?} compresses too little to archive.", row.path);
                        if !scope.only.is_empty() {
                            return Err(error("cleanup/estimate", reason));
                        }
                        lines.push(reason);
                        exclusions.push(
                            JsonObject::from([
                                ("selection", id.as_str().into()),
                                ("path", row.path.as_str().into()),
                                ("reason", "insufficient_compression".into()),
                            ])
                            .into(),
                        );
                        continue;
                    }
                }
            } else {
                None
            };
            (archive_device(project)?, Action::Archive { gzip })
        };
        if !found.insert(id.as_str()) {
            return Err(error("cleanup/changed", "ambiguous recommendation"));
        }
        candidates.push(Candidate {
            row,
            facts: f,
            id,
            action,
            destination,
        });
    }
    if !scope.only.is_empty() && found != scope.only {
        return Err(error(
            "cleanup/changed",
            "one or more requested trees are unavailable on this drive. Preview again",
        ));
    }
    // When narrowing to a device, show immediate savings ahead of delayed ones.
    if scope.drive.is_some() {
        candidates.sort_by_key(|c| std::cmp::Reverse(c.rank()));
    }
    let dedup = if scope.estimate && !batch.is_empty() {
        accounting::dedup::measure(plan, &batch, &stores).ok()
    } else {
        None
    };
    let mut volumes = BTreeMap::<u64, Volume>::new();
    for c in &candidates {
        let source = volumes.entry(c.facts.device).or_default();
        match c.action {
            Action::Archive { gzip } => {
                source.removed += c.row.archive_bytes();
                let dest = volumes.entry(c.destination).or_default();
                if let Some(n) = gzip {
                    dest.archive += n;
                } else {
                    dest.unpriced = true;
                }
            }
            Action::Quarantine { first } => {
                source.later += c.facts.allocated_bytes;
                let dest = volumes.entry(c.destination).or_default();
                dest.first |= first;
                dest.rescue += c.facts.rescue_bytes;
            }
        }
    }
    if !scope.estimate && volumes.values().any(|v| v.unpriced) {
        lines.push("Use --estimate to measure compression without writing archives.".into());
    }
    if let Some(device) = scope.drive {
        lines.push(format!("Only worktrees on device {device} are in scope."));
    }
    let effects = volumes
        .into_iter()
        .map(|(device, v)| {
            let payload = dedup
                .as_ref()
                .and_then(|d| d.get(&device))
                .map(|p| p.distinct - p.existing);
            v.render(device, payload, &mut lines)
        })
        .collect();
    Ok(Selection {
        candidates,
        filesystems: Value::Array(effects),
        overview: lines,
        exclusions,
    })
}

#[derive(Default)]
struct Volume {
    removed: u64,
    archive: u64,
    rescue: u64,
    later: u64,
    first: bool,
    unpriced: bool,
}

impl Volume {
    fn render(&self, device: u64, payload: Option<u64>, lines: &mut Vec<String>) -> Value {
        let cost = payload.unwrap_or(self.rescue).saturating_add(self.archive);
        let priced = !self.first && !self.unpriced;
        let net = |released: u64| {
            priced
                .then(|| i64::try_from(i128::from(released) - i128::from(cost)).ok())
                .flatten()
        };
        let now = net(self.removed);
        let later = net(self.removed.saturating_add(self.later));
        // Budget for all payloads before counting any originals as freed.
        let headroom = self.rescue.saturating_add(self.archive);
        let peak = if priced {
            bytes(headroom as f64)
        } else {
            "unknown".into()
        };
        lines.push(format!("Device {device}  ·  net now {}  ·  after separate purge {}  ·  temporary budget {peak}",accounting::signed(now),accounting::signed(later)));
        if self.first {
            lines.push("  Initial project save required. Its cost is unknown.".into());
        }
        if self.rescue > 0 && payload.is_none() {
            lines.push("  Rescue assumes a full copy before sharing.".into());
        }
        JsonObject::from([
            ("device", number(device)),
            ("archive_input_bytes", number(self.removed)),
            (
                "archive_write_bytes",
                if self.unpriced {
                    Value::Null
                } else {
                    number(self.archive)
                },
            ),
            ("rescue_logical_bytes", number(self.rescue)),
            (
                "incremental_rescue_bytes",
                payload.map_or(Value::Null, number),
            ),
            ("initial_save_unpriced", self.first.into()),
            ("after_purge_additional_bytes", number(self.later)),
            (
                "estimated_net_now_bytes",
                now.map_or(Value::Null, Value::Int),
            ),
            (
                "estimated_net_after_purge_bytes",
                later.map_or(Value::Null, Value::Int),
            ),
            (
                "temporary_budget_bytes",
                if priced {
                    number(headroom)
                } else {
                    Value::Null
                },
            ),
        ])
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_reserves_whole_rows_without_exceeding_two_gib() {
        let mut left = GZIP_BUDGET;
        for _ in 0..3 {
            assert!(reserve(&mut left, 512 << 20));
        }
        assert!(reserve(&mut left, 1));
        assert!(!reserve(&mut left, 512 << 20));
        assert!(reserve(&mut left, (512 << 20) - 1));
        assert!(!reserve(&mut left, 1));
        assert_eq!(left, 0);
    }

    #[test]
    fn mixed_costs_separate_initial_payload_from_peak_and_eventual_purge() {
        let volume = Volume {
            removed: 1024,
            archive: 256,
            rescue: 1800,
            later: 2000,
            ..Volume::default()
        };
        for (payload, now) in [(Some(100), 668), (None, -1032)] {
            let doc = volume.render(1, payload, &mut Vec::new());
            let row = doc.as_object().unwrap();
            assert_eq!(row.get("temporary_budget_bytes"), Some(&Value::Int(2056)));
            assert_eq!(row.get("estimated_net_now_bytes"), Some(&Value::Int(now)));
            assert_eq!(
                row.get("estimated_net_after_purge_bytes"),
                Some(&Value::Int(now + 2000))
            );
        }
    }

    #[test]
    fn an_unknown_initial_save_or_gzip_write_withholds_net_and_budget() {
        for first in [false, true] {
            let volume = Volume {
                first,
                unpriced: !first,
                removed: 8192,
                later: 4096,
                ..Volume::default()
            };
            let doc = volume.render(1, Some(0), &mut Vec::new());
            let row = doc.as_object().unwrap();
            for key in [
                "estimated_net_now_bytes",
                "estimated_net_after_purge_bytes",
                "temporary_budget_bytes",
            ] {
                assert_eq!(row.get(key), Some(&Value::Null));
            }
            assert_eq!(
                row.get("after_purge_additional_bytes"),
                Some(&Value::Int(4096))
            );
        }
    }
}
