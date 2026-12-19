//! Which released workspace a recycle may take: the quick and deep checks,
//! the holder scan, carried roots, and the tool state that is reported.

use super::*;

/// Plan a recycle, using temporary Git files in the store.
pub fn plan(registry: &Registry, request: RecycleRequest) -> Result<Planned, CheckpointError> {
    plan_inner(registry, request, false, None)
}

/// Plan a recycle without writing in the project, workspace or store.
pub fn preview(registry: &Registry, request: RecycleRequest) -> Result<Planned, CheckpointError> {
    plan_inner(registry, request, true, None)
}

/// [`plan`] (or, with `preview`, [`preview`]) from a source half the caller
/// already planned for `request.new` (`create::plan_auto` with something
/// released): it is not planned twice.
pub fn plan_from(
    registry: &Registry,
    request: RecycleRequest,
    source: NewPlan,
    preview: bool,
) -> Result<Planned, CheckpointError> {
    plan_inner(registry, request, preview, Some(source))
}

/// The project's workspaces that their owners released.
fn released_in(
    registry: &Registry,
    project: &Option<String>,
) -> Result<Vec<Record>, CheckpointError> {
    let mut records = registry.list()?.records;
    records.retain(|r| r.state == STATE_READY && r.released_at.is_some());
    records.retain(|r| r.project_id == *project);
    Ok(records)
}

fn plan_inner(
    registry: &Registry,
    request: RecycleRequest,
    preview: bool,
    source: Option<NewPlan>,
) -> Result<Planned, CheckpointError> {
    let started = Instant::now();
    let barriers_from = SyncCounts::now();
    if request.new.path.is_some() {
        return Err(fail(
            "ws/recycle-path",
            "a recycled tree stays where it is (its build output only works there), so \
             --recycle takes no --path",
        ));
    }
    let source = match source {
        Some(source) => source,
        None => crate::create::plan_source(registry, request.new.clone(), preview)?,
    };
    let named = matches!(request.choice, Choice::Named(_));
    let nothing = |reason: String, considered: Vec<Considered>, notes: Vec<String>| {
        Ok(Planned::Nothing {
            reason,
            considered,
            notes,
        })
    };
    if let Method::Git { reason } = &source.method {
        let why = format!(
            "a checkout of {} is not written from the store ({reason}), so its bytes are \
             git's to write: a recycle never writes them",
            short(&source.commit)
        );
        if named {
            return Err(fail("ws/recycle-git-path", why));
        }
        // What was not taken, all the same: the build output in it is not used.
        let released = released_in(registry, &source.request.project_id)?;
        let considered = released.iter().map(|record| Considered {
            refusal: Some(("ws/recycle-git-path", why.clone())),
            ..Considered::of(record)
        });
        return nothing(why.clone(), considered.collect(), source.notes.clone());
    }
    let (Some(tree), Some(repo)) = (source.tree.clone(), source.repo.as_ref()) else {
        return nothing(
            "the new commit's tree could not be read in process".to_string(),
            Vec::new(),
            source.notes.clone(),
        );
    };
    let project_real = checkpoint_fs::ntfs::real_path(&source.request.project_root)
        .unwrap_or_else(|_| source.request.project_root.clone());
    let candidates: Vec<Record> = match &request.choice {
        Choice::Named(selector) => vec![resolve_named(registry, &source, selector)?],
        Choice::Auto => released_in(registry, &source.request.project_id)?,
    };
    let new_rows: HashMap<&str, (u32, Oid)> = tree
        .rows
        .iter()
        .map(|r| (r.path.as_str(), (r.mode, r.oid)))
        .collect();
    let mut considered: Vec<Considered> = Vec::new();
    for record in &candidates {
        let mut row = Considered::of(record);
        if let Err(err) = quick_check(registry, record, &source, &project_real) {
            if named {
                return Err(err);
            }
            row.refusal = Some((err.code, err.message));
        } else {
            row.drift = drift_of(repo, Path::new(&record.path), &new_rows, &tree);
        }
        considered.push(row);
    }
    // Warmest first: fewest paths to rewrite; an unknown drift last.
    let mut order: Vec<usize> = (0..considered.len())
        .filter(|i| considered[*i].refusal.is_none())
        .collect();
    order.sort_by_key(|i| (considered[*i].drift.is_none(), considered[*i].drift, *i));
    let mut steps: Vec<(&'static str, u64)> = vec![("plan.candidates", ms(started))];
    // The automatic route's build time, read once by the caller (`ws new`
    // reads `ckpt.buildSeconds` only when something is released): used
    // only when there is a tree to judge.
    let build = request.automatic.clone().filter(|_| !order.is_empty());
    let tracked = tree.rows.len() as u64;
    for index in order {
        let record = candidates[index].clone();
        if let Some(build) = &build {
            // Before the deep look, a gap without the carried output: a
            // tree that loses even so is not looked at.
            let first = cost::estimate(tracked, considered[index].drift, None, build);
            if first.verdict == cost::Verdict::Slower {
                considered[index].refusal = Some((SLOWER, first.describe()));
                considered[index].estimate = Some(first);
                continue;
            }
        }
        match deep_check(
            registry,
            &record,
            &source,
            &tree,
            How {
                sudo_scan: request.sudo_scan,
                preview,
                named,
            },
            &mut steps,
        ) {
            Ok(found) => {
                let drift = considered[index].drift;
                let estimate = build.as_ref().map(|build| {
                    // Bytes where the plan measured them (not on Linux): reported,
                    // never decided on.
                    cost::estimate(
                        tracked,
                        drift,
                        Some((found.carried.0, found.carried.1)),
                        build,
                    )
                });
                if let Some(e) = &estimate {
                    considered[index].estimate = Some(e.clone());
                    let code = match e.verdict {
                        cost::Verdict::Pays => None,
                        cost::Verdict::NoOutput => Some(NO_OUTPUT),
                        cost::Verdict::Slower => Some(SLOWER),
                    };
                    if let Some(code) = code {
                        considered[index].refusal = Some((code, e.describe()));
                        continue;
                    }
                }
                let mut notes = source.notes.clone();
                notes.extend(found.notes);
                let tool_state = tool_state_notes(Path::new(&record.path));
                return Ok(Planned::Recycle(Box::new(RecyclePlan {
                    tree: PathBuf::from(&record.path),
                    old: record,
                    drift,
                    considered,
                    saved: found.saved,
                    carried: found.carried,
                    policy: found.policy,
                    old_git: found.git,
                    sudo_scan: request.sudo_scan,
                    estimate,
                    notes,
                    tool_state,
                    steps,
                    started,
                    barriers_from,
                    source,
                })));
            }
            Err(err) => {
                if named {
                    return Err(err);
                }
                considered[index].uninspectable = uninspectable_of(&err.detail);
                considered[index].refusal = Some((err.code, err.message));
            }
        }
    }
    let reason = if considered.is_empty() {
        format!(
            "no workspace of this project is released ({} releases one)",
            if cfg!(windows) {
                "`ckpt ws release` with its name"
            } else {
                "`ckpt ws release <name>`"
            }
        )
    } else if considered.iter().all(Considered::passed_over) {
        // No check refused a tree, and none would pay off (some were not
        // checked: they lose even before their build output is counted):
        // the warmest one's estimate says why.
        let first = considered
            .iter()
            .min_by_key(|c| (c.drift.is_none(), c.drift))
            .expect("not empty");
        let why = first.refusal.as_ref().map_or("", |(_, m)| m.as_str());
        format!(
            "no released tree is worth recycling: for {}, {why}",
            first.name
        )
    } else {
        let mut reason = format!(
            "none of the {} released workspace(s) {}: {}",
            considered.len(),
            if considered.iter().any(Considered::passed_over) {
                "was taken"
            } else {
                "can be recycled"
            },
            considered
                .iter()
                .filter_map(|c| c
                    .refusal
                    .as_ref()
                    .map(|(code, _)| format!("{} ({code})", c.name)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let blocked: Vec<&Considered> = considered.iter().filter(|c| c.needs_sudo_scan()).collect();
        if let Some(first) = blocked.first() {
            let names = blocked
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            // With --sudo-scan the first refusal says what went wrong with it
            // (the helper's problem, or processes it did not answer for).
            let why = match (&first.refusal, request.sudo_scan) {
                (Some((_, message)), true) => format!("{}: {message}", first.name),
                _ => format!(
                    "{} of your processes cannot be inspected without privilege ({}). {}",
                    first.uninspectable.len(),
                    crate::activity::name_processes(&first.uninspectable),
                    crate::activity::uninspectable_advice(SudoScan::Off)
                ),
            };
            reason.push_str(&format!(
                ". Whether a process uses {names} cannot be told: {why}"
            ));
        }
        reason
    };
    nothing(reason, considered, source.notes.clone())
}

/// `--recycle-from <selector>`: a workspace by name, id or path, or a slot
/// folder of the project's workspaces directory by its name.
pub(super) fn resolve_named(
    registry: &Registry,
    source: &NewPlan,
    selector: &str,
) -> Result<Record, CheckpointError> {
    match registry.resolve(selector) {
        Ok(record) => Ok(record),
        Err(err)
            if err.code == "ws/no-such-workspace"
                && !selector.contains(std::path::is_separator) =>
        {
            match crate::create::workspaces_dir(&source.request.project_root) {
                Some(dir) if dir.join(selector).exists() => {
                    registry.resolve(&dir.join(selector).to_string_lossy())
                }
                _ => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

/// The checks that read only the record, the marker and git's
/// registration: anything that fails here is never looked at further.
pub(super) fn quick_check(
    registry: &Registry,
    record: &Record,
    source: &NewPlan,
    project_real: &Path,
) -> Result<(), CheckpointError> {
    match record.state.as_str() {
        STATE_READY => {}
        other => {
            return Err(fail(
                "ws/recycle-not-ready",
                format!(
                    "{} is {other}, not a ready workspace: only a released ready workspace's \
                     tree is recycled",
                    record.name
                ),
            ))
        }
    }
    if record.released_at.is_none() {
        return Err(fail(
            "ws/recycle-not-released",
            format!(
                "{} was never released: a tree is recycled only after {} says its owner is done \
                 with it (looking idle is not enough)",
                record.name,
                advice::release_command(registry.store(), &record.name)
            ),
        ));
    }
    if record.project_id != source.request.project_id {
        return Err(fail(
            "ws/recycle-other-project",
            format!("{} belongs to another project of this store", record.name),
        ));
    }
    if let Some(session) = &record.session {
        use crate::session::{session_state, ScopeState};
        match session_state(session) {
            ScopeState::Ended => {}
            ScopeState::Running { processes } => {
                return Err(fail(
                    "ws/session-active",
                    format!(
                        "{}'s `ws run` session is still running ({})",
                        record.name,
                        crate::session::processes_in(processes, &session.unit)
                    ),
                ))
            }
            ScopeState::CannotTell(why) => {
                return Err(fail(
                    "ws/cannot-tell",
                    format!(
                        "whether {}'s `ws run` session ({}) ended cannot be told: {why}",
                        record.name, session.unit
                    ),
                ))
            }
        }
    }
    crate::reclaim::require_live(&source.request.store, record)?;
    registry.refuse_unless_ours(record)?;
    let tree = Path::new(&record.path);
    let real = checkpoint_fs::ntfs::real_path(tree).unwrap_or_else(|_| tree.to_path_buf());
    if checkpoint_fs::ntfs::same_path(&real, project_real) {
        return Err(fail(
            "ws/recycle-project-tree",
            "the project's own tree is never recycled",
        ));
    }
    if registration_of(&tree.join(".git"), &source.common_dir).is_none() {
        return Err(fail(
            "ws/recycle-not-linked",
            format!(
                "{} is not a linked worktree of {} (its .git is not a registration of that \
                 repository): a recycle switches a worktree of this project's repository, \
                 nothing else",
                record.path,
                source.common_dir.display()
            ),
        ));
    }
    Ok(())
}

/// How many paths differ (content, mode, presence) between the commit the
/// tree's HEAD names and the new tree. `None` when that cannot be read.
pub(super) fn drift_of(
    repo: &GitRepo,
    tree: &Path,
    new_rows: &HashMap<&str, (u32, Oid)>,
    new_tree: &GitTree,
) -> Option<u64> {
    // The repository `repo` was opened following alternates (`ws new`'s
    // reader); the tree's HEAD is read the same way.
    let head = crate::git_metadata::head_following_alternates(tree)?;
    let oid = Oid::from_hex(head.as_bytes())?;
    let TreeVerdict::Ok(old) = import::read_tree(repo, oid).ok()? else {
        return None;
    };
    let mut differ = 0u64;
    let mut seen = 0usize;
    for row in &old.rows {
        match new_rows.get(row.path.as_str()) {
            Some((mode, oid)) => {
                seen += 1;
                if *mode != row.mode || *oid != row.oid {
                    differ += 1;
                }
            }
            None => differ += 1,
        }
    }
    differ += (new_tree.rows.len() - seen.min(new_tree.rows.len())) as u64;
    Some(differ)
}

/// What the deep look at a candidate found.
pub(super) struct Found {
    saved: (u64, u64),
    carried: (u64, Option<u64>, Vec<String>),
    policy: ResolvedPolicy,
    git: GitRecord,
    notes: Vec<String>,
}

/// How the deep look is made.
#[derive(Clone, Copy)]
pub(super) struct How {
    sudo_scan: bool,
    preview: bool,
    /// The owner asked for this very workspace: it is worth the time to name
    /// the program that is in the way (Windows).
    #[cfg_attr(not(windows), allow(dead_code))]
    named: bool,
}

/// Everything else: the holder scan, the reclaim plan's refusals, git's
/// state, the layout against the new commit, the tree's own configuration.
pub(super) fn deep_check(
    registry: &Registry,
    record: &Record,
    source: &NewPlan,
    new_tree: &GitTree,
    look: How,
    steps: &mut Vec<(&'static str, u64)>,
) -> Result<Found, CheckpointError> {
    let preview = look.preview;
    let tree = Path::new(&record.path);
    let t = Instant::now();
    // On Windows the plan of the reclaim, below, looks at every file.
    #[cfg(windows)]
    windows::holders_check(tree, false, look.named)?;
    #[cfg(not(windows))]
    holders_check(tree, look.sudo_scan)?;
    steps.push(("plan.holders", ms(t)));
    let t = Instant::now();
    crate::reclaim::require_project_head(registry.store())?;
    let plan = crate::reclaim::plan(
        registry,
        record.clone(),
        &crate::reclaim::ReclaimOptions {
            // The previous agent's branch stays where it is: commits on it
            // are not lost by a recycle.
            keep_branch: true,
            stale: false,
            recycle: true,
        },
    )?;
    let crate::reclaim::Plan::Fresh(plan) = plan else {
        return Err(fail(
            "ws/recycle-not-ready",
            format!("{} is not a ready workspace", record.name),
        ));
    };
    if let Some(blocker) = plan
        .blockers
        .iter()
        .find(|b| b.cannot_tell)
        .or_else(|| plan.blockers.first())
    {
        return Err(blocker_error(blocker));
    }
    #[cfg(windows)]
    let _ = look.sudo_scan;
    let Some(status) = plan.status.as_ref() else {
        return Err(fail("ws/cannot-tell", "the tree could not be looked at"));
    };
    let crate::reclaim::VcsReclaim::Git(git) = &plan.vcs else {
        return Err(fail(
            "ws/recycle-not-linked",
            format!("{} is not a git worktree git can read", record.path),
        ));
    };
    let same_repo = match (
        checkpoint_fs::ntfs::real_path(&git.common_dir),
        checkpoint_fs::ntfs::real_path(&source.common_dir),
    ) {
        (Ok(a), Ok(b)) => checkpoint_fs::ntfs::same_path(&a, &b),
        _ => false,
    };
    if !git.linked || git.storage != crate::reclaim::Storage::Outside || !same_repo {
        return Err(fail(
            "ws/recycle-not-linked",
            format!(
                "{} is not a linked worktree of {}",
                record.path,
                source.common_dir.display()
            ),
        ));
    }
    staged_check(tree)?;
    let roots: Vec<String> = status
        .classification
        .ignored_roots
        .iter()
        .map(|r| r.path.clone())
        .collect();
    if let Some(why) = layout_conflict(&roots, new_tree)
        .or_else(|| ignored_in_commit(&status.policy.ignore, new_tree))
    {
        return Err(fail("ws/recycle-path-conflict", why));
    }
    let protected = [
        source.request.project_root.as_path(),
        registry.store(),
        &source.common_dir,
    ];
    #[cfg(windows)]
    {
        windows::time_to_place(tree, &roots, true)?;
        let streams = plan.named_streams.as_ref();
        windows::refuse_losses(tree, &status.policy, registry.store(), streams)?;
    }
    carried_roots_check(
        tree,
        &source.common_dir,
        &source.commit,
        &roots,
        registry.store(),
        preview.then_some(protected.as_slice()),
    )?;
    // The tree's own configuration (its `config.worktree`, say) applies to
    // what a checkout in it writes: judged as `ws new` judges the project's.
    let mut check = if preview {
        crate::create::AttrCheck::start_preview(tree, &protected, new_tree.tree.to_hex())
    } else {
        crate::create::AttrCheck::start(tree, registry.store(), new_tree.tree.to_hex())
    };
    check.send_paths(new_tree);
    if let Some(why) =
        crate::create::checkout_transforms(tree, &source.common_dir, new_tree, Some(check))
    {
        return Err(fail(
            "ws/recycle-git-path",
            format!(
                "a checkout in {} would not be the raw blobs ({why}); a recycle never writes \
                 such a tree",
                record.path
            ),
        ));
    }
    steps.push(("plan.check", ms(t)));
    let c = &status.classification;
    let mut roots_sorted = roots;
    roots_sorted.sort();
    Ok(Found {
        saved: plan.saved_totals(),
        carried: (
            c.ignored.files,
            // Counted by name only (Linux), the size is not known, unless
            // nothing is carried at all (review of d027d844, finding 6).
            (crate::observe::NAMES_CARRY_SIZES || c.ignored.files == 0).then_some(c.ignored.bytes),
            roots_sorted,
        ),
        policy: status.policy.clone(),
        git: GitRecord {
            layout: "linked_worktree".to_string(),
            branch: git.branch.clone(),
            head: git.head.clone(),
            common_dir: Some(git.common_dir.to_string_lossy().into_owned()),
            remote: None,
        },
        notes: Vec::new(),
    })
}

pub(super) fn blocker_error(blocker: &Blocker) -> CheckpointError {
    #[cfg(windows)]
    return windows::in_use_error(blocker);
    #[cfg(not(windows))]
    refusal(blocker.code, blocker.message.clone(), JsonObject::new())
}

/// [`holders_check`] right before the tree is changed, when every handle of
/// this run's own in it is closed.
pub(super) fn last_holders_check(tree: &Path, sudo_scan: bool) -> Result<(), CheckpointError> {
    #[cfg(windows)]
    {
        let _ = sudo_scan;
        windows::holders_check(tree, true, true)
    }
    #[cfg(not(windows))]
    holders_check(tree, sudo_scan)
}

/// Refuse a tree any process of the user holds, or one where that cannot
/// be told (unless `--sudo-scan` reads the processes the scan could not).
#[cfg(not(windows))]
pub(super) fn holders_check(tree: &Path, sudo_scan: bool) -> Result<(), CheckpointError> {
    let mut seen = crate::activity::observe_holders(tree);
    if sudo_scan {
        if let Err(why) = crate::activity::rescan_with_sudo(tree, &mut seen) {
            // `why` names the helper's problem and `ckpt ws setup-holder-scan`.
            return Err(refusal(
                "ws/cannot-tell",
                format!(
                    "--sudo-scan failed: {why}; whether any of {} of your processes ({}) uses \
                     {} cannot be told",
                    seen.unreadable_processes.len(),
                    crate::activity::name_processes(&seen.unreadable_processes),
                    tree.display()
                ),
                uninspectable_detail(&seen.unreadable_processes),
            ));
        }
    }
    if let Some(holder) = seen.holders.first() {
        return Err(refusal(
            "ws/recycle-in-use",
            format!(
                "{} (pid {}) is using {} ({} {}): a tree in use is never recycled",
                if holder.command.is_empty() {
                    "a process"
                } else {
                    &holder.command
                },
                holder.pid,
                tree.display(),
                holder.how,
                holder.path
            ),
            JsonObject::from([("pid", JsonValue::Int(i64::from(holder.pid)))]),
        ));
    }
    if !seen.process_scan || !seen.unreadable_processes.is_empty() {
        if seen.unreadable_processes.is_empty() {
            return Err(fail(
                "ws/cannot-tell",
                format!(
                    "whether any process uses {} cannot be told: the processes could not be \
                     listed (no /proc)",
                    tree.display()
                ),
            ));
        }
        return Err(refusal(
            "ws/cannot-tell",
            format!(
                "whether any process uses {} cannot be told ({} of your processes cannot be \
                 inspected without privilege: {}). {}",
                tree.display(),
                seen.unreadable_processes.len(),
                crate::activity::name_processes(&seen.unreadable_processes),
                crate::activity::uninspectable_advice(if sudo_scan {
                    SudoScan::Ran
                } else {
                    SudoScan::Off
                })
            ),
            uninspectable_detail(&seen.unreadable_processes),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn uninspectable_detail(processes: &[(u32, String)]) -> JsonObject {
    JsonObject::from([(UNINSPECTABLE, uninspectable_json(processes))])
}

/// Staged changes live only in the worktree's index, which a recycle
/// replaces: refused (commit or unstage them).
pub(super) fn staged_check(tree: &Path) -> Result<(), CheckpointError> {
    match git_run(tree, &["diff-index", "--cached", "--quiet", "HEAD", "--"]) {
        Ok(_) => Ok(()),
        Err(crate::git::GitError::Failed { .. }) => Err(fail(
            "ws/recycle-staged",
            format!(
                "{} has staged changes; the index is replaced by a recycle, so they would be \
                 lost. Commit them (or stash them: {}), then run it again",
                tree.display(),
                advice::code(&format!(
                    "git -C {} stash",
                    advice::quoted(&tree.to_string_lossy())
                ))
            ),
        )),
        Err(err) => Err(fail(
            "ws/cannot-tell",
            format!(
                "the index of {} could not be read: {}",
                tree.display(),
                err.reason()
            ),
        )),
    }
}

/// A path of the new commit that lies in, at or above a carried-forward
/// (ignored) root, or a root inside a gitlink: the tree cannot be both.
/// The first of `roots` that git would NOT ignore under `commit`'s rules:
/// the commit's `.gitignore` files on the way to each root, the
/// repository's `info/exclude` and the user's global excludes, asked of git
/// itself (`check-ignore`) in a scratch repository. A preview uses private
/// system temp space; an acting run uses the store's `tmp/`.
/// Every carried-forward root must be a real directory (`.ckptignore`
/// matches by path, git's `dir/` patterns match only a directory, so a link
/// or a file there can be ignored by one and not the other), and one git
/// ignores under the new commit's rules. Asked before anything is changed
/// (at plan time and again right before the clearing): the same question
/// asked after the placing can only stop a half-converted tree (review
/// round 2, finding 3).
pub(super) fn carried_roots_check(
    tree: &Path,
    common: &Path,
    commit: &str,
    roots: &[String],
    store: &Path,
    preview: Option<&[&Path]>,
) -> Result<(), CheckpointError> {
    let held = PlatformRootedDir::open(tree)?;
    for root in roots {
        match held.metadata(root) {
            Ok(Some(meta)) if meta.kind == EntryKind::Dir => {}
            Ok(Some(meta)) => {
                return Err(fail(
                    "ws/recycle-root-not-directory",
                    format!(
                        "{root}, which the ignore policy carries forward, is a {} and not a \
                         directory: git's directory patterns may not ignore it under the new \
                         commit, so this tree is not recycled",
                        if meta.kind == EntryKind::Symlink {
                            if cfg!(windows) {
                                "symbolic link or a junction"
                            } else {
                                "symbolic link"
                            }
                        } else {
                            "file"
                        }
                    ),
                ))
            }
            Ok(None) => {
                return Err(fail(
                    "ws/cannot-tell",
                    format!("{root} could not be looked at: it is gone"),
                ))
            }
            Err(err) => {
                return Err(fail(
                    "ws/cannot-tell",
                    format!("{root} could not be looked at: {}", err.message),
                ))
            }
        }
    }
    drop(held);
    if let Some(root) = root_not_ignored_by(tree, common, commit, roots, store, preview)? {
        return Err(fail(
            "ws/recycle-root-not-ignored",
            format!(
                "the new commit's .gitignore rules do not ignore {root}, which the ignore \
                 policy carries forward: `git status` would show it in the recycled tree"
            ),
        ));
    }
    Ok(())
}

pub(super) fn root_not_ignored_by(
    tree: &Path,
    common: &Path,
    commit: &str,
    roots: &[String],
    store: &Path,
    preview: Option<&[&Path]>,
) -> Result<Option<String>, CheckpointError> {
    if roots.is_empty() {
        return Ok(None);
    }
    let cannot = |why: String| {
        fail(
            "ws/cannot-tell",
            format!("whether git ignores the carried build output cannot be told: {why}"),
        )
    };
    let preview_scratch = preview
        .map(|protected| crate::git::PreviewScratch::new(tree, protected))
        .transpose()
        .map_err(cannot)?;
    let scratch = match &preview_scratch {
        Some(temp) => temp.path().to_owned(),
        None => {
            let path = store
                .join("tmp")
                .join(format!("recycle-ignore-{}", crate::create::new_hex(8)?));
            std::fs::create_dir_all(&path).map_err(|e| cannot(e.to_string()))?;
            path
        }
    };
    let result = (|| {
        // The input is the project's rules only: a Git template's `info/exclude`
        // or `config` is not one of them, so neither the preview nor the real
        // run takes the template, and both judge the same rules.
        git_run(&scratch, &["init", "-q", "--template="]).map_err(|e| cannot(e.reason()))?;
        std::fs::create_dir_all(scratch.join(".git/info")).map_err(|e| cannot(e.to_string()))?;
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        for root in roots {
            dirs.insert(String::new());
            let mut at = root.as_str();
            while let Some((up, _)) = at.rsplit_once('/') {
                dirs.insert(up.to_string());
                at = up;
            }
        }
        for dir in &dirs {
            let file = if dir.is_empty() {
                ".gitignore".to_string()
            } else {
                format!("{dir}/.gitignore")
            };
            if let Ok(bytes) = git_run(common, &["cat-file", "blob", &format!("{commit}:{file}")]) {
                let path = scratch.join(&file);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| cannot(e.to_string()))?;
                }
                // waits: no, the file is new, in a folder this run made.
                std::fs::write(&path, bytes).map_err(|e| cannot(e.to_string()))?;
            }
        }
        let exclude = common.join("info/exclude");
        match checkpoint_fs::wait_limit::bounded(|| std::fs::read(&exclude)) {
            // waits: no, the file is new, in a folder this run made.
            Ok(exclude) => std::fs::write(scratch.join(".git/info/exclude"), exclude)
                .map_err(|e| cannot(e.to_string()))?,
            Err(e) if staging::is_gone(&e) => {}
            Err(e) => return Err(cannot(format!("{}: {e}", exclude.display()))),
        }
        // The excludes file the tree itself uses (its repository's or its
        // `config.worktree`'s `core.excludesFile`; else the user's default,
        // which the scratch reads the same way).
        let excludes = git_run(tree, &["config", "--path", "--get", "core.excludesFile"])
            .map(crate::create::git_text)
            .ok()
            .filter(|p| !p.is_empty());
        let setting = excludes.map(|p| format!("core.excludesFile={p}"));
        let config: Vec<&str> = setting.iter().map(String::as_str).collect();
        for root in roots {
            std::fs::create_dir_all(scratch.join(root)).map_err(|e| cannot(e.to_string()))?;
            match crate::git::run_configured(
                &scratch,
                &config,
                &["check-ignore", "-q", "--no-index", &format!("{root}/")],
            ) {
                Ok(_) => {}
                Err(crate::git::GitError::Failed { .. }) => return Ok(Some(root.clone())),
                Err(e) => return Err(cannot(e.reason())),
            }
        }
        Ok(None)
    })();
    if preview_scratch.is_none() {
        let _ = checkpoint_fs::wait_limit::bounded(|| std::fs::remove_dir_all(&scratch));
    }
    result
}

/// A path of the new commit that `.ckptignore` names: the walk that verifies
/// the result never sees it, so a recycle could neither write nor verify it.
pub(super) fn ignored_in_commit(
    ignore: &checkpoint_capture::IgnoreSet,
    tree: &GitTree,
) -> Option<String> {
    tree.rows
        .iter()
        .map(|r| r.path.as_str())
        .chain(tree.gitlinks.iter().map(String::as_str))
        .find(|path| checkpoint_capture::ignore::is_ignored(path, ignore))
        .map(|path| {
            format!(
                "the new commit tracks {path}, which the ignore policy names as rebuildable output: \
                 a recycle carries such paths forward unseen, so it cannot write or verify it"
            )
        })
}

pub(super) fn layout_conflict(roots: &[String], tree: &GitTree) -> Option<String> {
    #[cfg(windows)]
    if let Some(why) = windows::names_conflict(roots, tree) {
        return Some(why);
    }
    // What Windows takes for one name is one here.
    let name = |path: &str| match cfg!(windows) {
        true => checkpoint_fs::ntfs::fold_for_ntfs(path),
        false => path.to_string(),
    };
    let under = |path: &str, root: &str| {
        path == root
            || path
                .strip_prefix(root)
                .is_some_and(|rest| rest.starts_with('/'))
    };
    let tracked: Vec<(&str, String)> = tree
        .rows
        .iter()
        .map(|r| r.path.as_str())
        .chain(tree.gitlinks.iter().map(String::as_str))
        .map(|path| (path, name(path)))
        .collect();
    for root in roots {
        let folded = name(root);
        for (path, is) in &tracked {
            if under(is, &folded) {
                return Some(format!(
                    "the new commit tracks {path}, inside {root}, which the ignore policy names as \
                     rebuildable output that a recycle carries forward untouched"
                ));
            }
            if under(&folded, is) {
                return Some(format!(
                    "the new commit has {path} where the tree holds the rebuildable {root} \
                     inside a directory of that name"
                ));
            }
        }
    }
    None
}

/// Where other programs keep state by this folder's path, so a later agent
/// in the same folder can see an earlier one's history. Reported, never
/// touched: they are outside the workspace and the store.
pub fn tool_state_notes(tree: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let text = tree.to_string_lossy();
    let home = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    if let Some(home) = std::env::var_os(home).map(PathBuf::from) {
        let key: String = text
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let claude = home.join(".claude").join("projects").join(&key);
        out.push(format!(
            "Claude Code keeps sessions and memory for this folder in {}{}",
            claude.display(),
            if claude.exists() {
                " (present: the previous agent's history is there)"
            } else {
                " (not present now)"
            }
        ));
    }
    out.push(
        "editors (VS Code, Cursor) keep per-folder state under their workspaceStorage, keyed by \
         the folder's path; direnv's `allow` and shell history tools (zoxide, atuin) key by it too"
            .to_string(),
    );
    out.push(
        "a build directory kept outside the tree but keyed by its path (a CARGO_TARGET_DIR \
         under ~/.cache/<tool>/<hash of the path>) is reused as well: that is the warm build"
            .to_string(),
    );
    out
}

// ---------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------
