//! Discovery order is stable regardless of which inventory finishes first.
use super::*;
use checkpoint_fs::ntfs::same_path;
use std::collections::HashMap;
use std::io::{self, IsTerminal};
use std::time::Instant;

// Limit parallel work to a consecutive run of unregistered trees. A
// workspace elsewhere in the same repository must not serialize this run.
fn batch_len(list: &[protect::Listed], width: usize, registered: impl Fn(&Path) -> bool) -> usize {
    list.iter()
        .take(width)
        .take_while(|at| at.path.as_deref().is_some_and(|tree| !registered(tree)))
        .count()
        .max(1)
}

fn measure(
    batch: &[protect::Listed],
    examine: &(impl Fn(&protect::Listed) -> Row + Sync),
    finish_previous: impl FnOnce() -> Result<(), CliError>,
) -> Result<Vec<Row>, CliError> {
    // A singleton may be registered and need its own privileged check.
    // Finish the previous checks before examining it.
    if let [one] = batch {
        finish_previous()?;
        return Ok(vec![examine(one)]);
    }
    std::thread::scope(|scope| {
        let pending: Vec<_> = batch
            .iter()
            .map(|at| {
                let job = std::thread::Builder::new().spawn_scoped(scope, move || examine(at));
                (at, job)
            })
            .collect();
        // Overlap only read-only Git and file measurements with the
        // preceding batch's serial process checks. Keep discovery order.
        finish_previous()?;
        let mut rows = Vec::with_capacity(batch.len());
        for (at, job) in pending {
            rows.push(match job {
                Ok(thread) => thread
                    .join()
                    .unwrap_or_else(|e| std::panic::resume_unwind(e)),
                Err(_) => examine(at),
            });
        }
        Ok(rows)
    })
}

#[test]
fn an_unrelated_registration_does_not_serialize_external_trees() {
    let listed = (0..16)
        .map(|n| protect::Listed {
            path: (n != 11).then(|| format!("/trees/{n}").into()),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let registered = |path: &Path| path == Path::new("/trees/9");
    let mut rest = listed.as_slice();
    let mut lengths = Vec::new();
    while !rest.is_empty() {
        let n = batch_len(rest, 8, registered);
        lengths.push(n);
        rest = &rest[n..];
    }
    assert_eq!(lengths, [8, 1, 1, 1, 1, 4]);
    assert_eq!(batch_len(&listed, 1, registered), 1);
    assert_eq!(batch_len(&listed[9..], 8, |_| false), 2);
}

impl Plan {
    pub(in crate::cleanup) fn preview(
        p: &ParsedArgs,
        paths: &[String],
        opts: Options,
        history: bool,
    ) -> Result<Self, CliError> {
        // The full-screen picker already owns its progress display. The
        // one-prompt recommendation still needs feedback while it scans.
        if history || (p.flag_bool("interactive") && !opts.recommend) || p.flag_bool("yes") {
            return Self::scan(paths, opts, history);
        }
        Self::scan_progress(paths, opts, false, Self::preview_progress(p))
    }

    pub(in crate::cleanup) fn terminal_preview(p: &ParsedArgs) -> bool {
        !p.flag_bool("json") && io::stdout().is_terminal() && io::stderr().is_terminal()
    }

    // Announce the scan before project discovery can block on Git or a slow
    // mount. Progress is best effort and has no bearing on the result.
    pub(in crate::cleanup) fn preview_progress(
        p: &ParsedArgs,
    ) -> impl FnMut(usize, usize) -> io::Result<()> {
        let visible = Self::terminal_preview(p);
        let mut last = Instant::now();
        let mut start = last;
        if visible {
            let _ = writeln!(io::stderr(), "Scanning linked worktrees...");
        }
        move |done, total| {
            if visible && (done == 0 || done == total || last.elapsed() >= Duration::from_secs(1)) {
                let ms = start.elapsed().as_millis();
                if done == 0 {
                    let _ = writeln!(
                        io::stderr(),
                        "Discovered {total} linked worktrees in {ms} ms."
                    );
                    start = Instant::now();
                } else {
                    let _ = writeln!(
                        io::stderr(),
                        "Inspected {done} of {total} worktrees in {ms} ms."
                    );
                }
                last = Instant::now();
            }
            Ok(())
        }
    }

    pub fn scan(paths: &[String], opts: Options, history: bool) -> Result<Self, CliError> {
        Self::scan_progress(paths, opts, history, |_, _| Ok(()))
    }

    pub fn scan_progress(
        paths: &[String],
        opts: Options,
        history: bool,
        progress: impl FnMut(usize, usize) -> std::io::Result<()>,
    ) -> Result<Self, CliError> {
        Self::scan_roots(
            crate::projects::roots(paths)?,
            opts,
            history,
            None,
            progress,
        )
    }

    pub(in crate::cleanup) fn scan_roots(
        roots: Vec<crate::projects::Root>,
        opts: Options,
        history: bool,
        mut refresh: Option<&mut report::Refresh>,
        mut progress: impl FnMut(usize, usize) -> std::io::Result<()>,
    ) -> Result<Self, CliError> {
        let advisory = refresh.is_some();
        let (active, ownership_key) = if history {
            Default::default()
        } else {
            builds::ownership()?
        };
        if let Some(cache) = refresh.as_deref_mut() {
            cache.check_ownership(&ownership_key);
        }
        // A worktree can move while it is claimed. Check both the original
        // name and directory identity, with at most one stat per lookup.
        let paths = active
            .iter()
            .map(|o| Path::new(&o.checkout))
            .collect::<BTreeSet<_>>();
        let identities = active
            .iter()
            .filter_map(|o| o.identity.as_deref())
            .collect::<BTreeSet<_>>();
        let held_tree = |tree: &Path| {
            paths.contains(tree)
                || (!identities.is_empty()
                    && crate::projects::identity(tree)
                        .is_ok_and(|id| identities.contains(id.as_str())))
        };
        let mut plan = Self {
            ownership_key,
            ..Self::default()
        };
        for (path, project) in roots {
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
            let legacy = active
                .iter()
                .filter_map(|o| o.legacy_project.as_deref())
                .any(|p| same_path(Path::new(p), &repo.project.dir));
            let claimed = |tree: &Path| legacy || held_tree(tree);
            let registry = Registry::open(repo.project.dir.join(DEFAULT_STORE_DIR));
            let mut seen = BTreeSet::new();
            let claims = |r: &Record, tree: &Path| {
                !registry::is_history(&r.state) && same_path(Path::new(&r.path), tree)
            };
            let examine = |at: &protect::Listed| {
                let mut row = Row::new(n, at.shown.clone(), None);
                row.head.clone_from(&at.head);
                row.branch.clone_from(&at.branch);
                if let Some(tree) = at.path.as_deref() {
                    row.path = tree.to_string_lossy().into_owned();
                    row.held = counts.get(tree).copied().unwrap_or_default();
                    row.unreadable = unreadable;
                    let mut records = repo.records.iter().filter(|r| claims(r, tree));
                    if let Some(r) = records.next() {
                        row.record = Some(r.clone());
                        if records.next().is_some() {
                            row.problem("cleanup/ambiguous", "several records claim this path");
                        }
                    }
                    if claimed(tree) {
                        row.block(
                            "cleanup/claimed",
                            "an active build claim or agent session owns this checkout",
                        );
                    }
                    row.inspect(repo, &registry, at, tree, opts, advisory);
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
            let width = if repo.listed.len() >= 8 {
                std::thread::available_parallelism()
                    .map_or(1, |n| n.get().min(if advisory { 3 } else { 8 }))
            } else {
                1
            };
            let mut finish = |rows: Vec<Row>| -> Result<(), CliError> {
                if rows.is_empty() {
                    return Ok(());
                }
                completed += rows.len();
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
                    let mut mode = opts;
                    if advisory && row.archive_bytes() > 0 {
                        mode.archive_output = true;
                    }
                    row.finish(repo, &pending, mode, &plan.ownership_key);
                    plan.rows.push(row);
                }
                progress(completed, total)?;
                Ok(())
            };
            // Only a scheduled report can skip expensive measurements. No
            // cached row ever enters a Plan, even an advisory one.
            let missing;
            let mut rest = if let Some(cache) = refresh.as_deref_mut() {
                cache.begin_project(&repo.project);
                missing = repo
                    .listed
                    .iter()
                    .filter(|at| {
                        let Some(tree) = at.path.as_deref() else {
                            return true;
                        };
                        !repo.errors.is_empty()
                            || repo.records.iter().any(|r| claims(r, tree))
                            || counts.get(tree) != Some(&0)
                            || unreadable.is_none()
                            || (!opts.sudo_scan && unreadable != Some(0))
                            || claimed(tree)
                            || !cache.reuse(&repo.project, at, tree)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                missing.as_slice()
            } else {
                repo.listed.as_slice()
            };
            let mut previous = Vec::new();
            while !rest.is_empty() {
                let len = batch_len(rest, width, |tree| {
                    repo.records.iter().any(|r| claims(r, tree))
                });
                let (batch, next) = rest.split_at(len);
                rest = next;
                previous = measure(batch, &examine, || finish(previous))?;
            }
            finish(previous)?;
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
            plan.check_ownership_key()?;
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
