//! Discovery order is stable regardless of which inventory finishes first.
use super::*;
use checkpoint_fs::ntfs::same_path;
use std::collections::HashMap;

fn measure(
    batch: &[protect::Listed],
    examine: &(impl Fn(&protect::Listed) -> Row + Sync),
) -> Vec<Row> {
    let Some((first, rest)) = batch.split_first() else {
        return Vec::new();
    };
    std::thread::scope(|scope| {
        let pending: Vec<_> = rest
            .iter()
            .map(|at| {
                let job = std::thread::Builder::new().spawn_scoped(scope, move || examine(at));
                (at, job)
            })
            .collect();
        let mut rows = vec![examine(first)];
        for (at, job) in pending {
            rows.push(match job {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e)),
                Err(_) => examine(at),
            });
        }
        rows
    })
}

impl Plan {
    pub fn scan(paths: &[String], opts: Options, history: bool) -> Result<Self, CliError> {
        Self::scan_progress(paths, opts, history, |_, _| Ok(()))
    }

    pub fn scan_progress(
        paths: &[String],
        opts: Options,
        history: bool,
        mut progress: impl FnMut(usize, usize) -> std::io::Result<()>,
    ) -> Result<Self, CliError> {
        let mut plan = Self::default();
        for (path, project) in crate::projects::roots(paths)? {
            match project {
                Ok(project) => plan.projects.push(Repo::discover(project, history)),
                Err(why) => plan.unavailable.push((path, why)),
            }
        }
        let total = plan.projects.iter().map(|p| p.listed.len()).sum::<usize>();
        let mut completed = 0;
        progress(0, total)?;
        let listed_paths = plan
            .projects
            .iter()
            .flat_map(|repo| repo.listed.iter())
            .filter_map(|at| at.path.as_deref());
        let (counts, pending) = activity::inventory_processes(listed_paths);
        let unreadable = pending
            .process_scan
            .then_some(pending.unreadable_processes.len());
        let mut directories = HashMap::<(u64, u64), usize>::new();
        for (n, repo) in plan.projects.iter().enumerate() {
            let registry = Registry::open(repo.project.dir.join(DEFAULT_STORE_DIR));
            let mut seen = BTreeSet::new();
            let examine = |at: &protect::Listed| {
                let mut row = Row::new(n, at.shown.clone(), None);
                row.head.clone_from(&at.head);
                row.branch.clone_from(&at.branch);
                if let Some(tree) = at.path.as_deref() {
                    row.path = tree.to_string_lossy().into_owned();
                    row.held = counts.get(tree).copied().unwrap_or_default();
                    row.unreadable = unreadable;
                    let mut records = repo.records.iter().filter(|r| {
                        !registry::is_history(&r.state) && same_path(Path::new(&r.path), tree)
                    });
                    if let Some(r) = records.next() {
                        row.record = Some(r.clone());
                        if records.next().is_some() {
                            row.problem("cleanup/ambiguous", "several records claim this path");
                        }
                    }
                    row.inspect(repo, &registry, at, tree, opts);
                } else {
                    row.problem(
                        "cleanup/path",
                        "worktree path cannot be represented as UTF-8",
                    );
                }
                row
            };
            // Only independent, external worktrees share a batch. Managed
            // workspace checks and privileged process checks stay serial.
            let width = if repo.records.is_empty() && repo.listed.len() >= 8 {
                std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
            } else {
                1
            };
            for batch in repo.listed.chunks(width) {
                let rows = measure(batch, &examine);
                for mut row in rows {
                    if let Some(r) = &row.record {
                        seen.insert(r.workspace_id.clone());
                    }
                    if let Some(f) = &row.facts {
                        let key = (f.device, f.inode);
                        if let Some(first) = directories.get(&key) {
                            let original = &mut plan.rows[*first];
                            original.problem(
                                "cleanup/alias",
                                "this directory was listed more than once",
                            );
                            row.problem(
                                "cleanup/alias",
                                "directory already counted in another row",
                            );
                            row.facts = None;
                        } else {
                            directories.insert(key, plan.rows.len());
                        }
                    }
                    row.finish(repo, &pending, opts);
                    plan.rows.push(row);
                }
                completed += batch.len();
                progress(completed, total)?;
            }
            for r in &repo.records {
                if seen.contains(&r.workspace_id) {
                    continue;
                }
                if history {
                    if r.reclaim.is_none() && !registry::is_history(&r.state) {
                        continue;
                    }
                } else if registry::is_history(&r.state) {
                    continue;
                }
                let mut row = Row::new(n, r.path.clone(), Some(r.clone()));
                row.ownership = "registry";
                let git = r.reclaim.as_ref().and_then(|q| q.git.as_ref());
                row.branch = git
                    .and_then(|g| g.branch.clone())
                    .or_else(|| r.worktree.as_ref().and_then(|w| w.branch.clone()));
                row.head = git.and_then(|g| g.head.clone());
                if let Err(e) = registry.refuse_unless_ours(r) {
                    row.problem(e.code, e.message);
                } else {
                    row.saved(&registry);
                    if !history && r.state == registry::STATE_READY {
                        row.block(
                            "cleanup/registry-only",
                            "outside the linked worktree list. Inspect with ckpt ws list",
                        );
                    }
                }
                plan.rows.push(row);
            }
        }
        if history {
            plan.rows.sort_by(|a, b| b.saved_at().cmp(a.saved_at()));
        } else {
            plan.rows.sort_by_key(|r| {
                (
                    r.priority(),
                    std::cmp::Reverse(r.output_bytes()),
                    r.assessment() != "likely_finished",
                    std::cmp::Reverse(r.allocated()),
                )
            });
        }
        Ok(plan)
    }
}
