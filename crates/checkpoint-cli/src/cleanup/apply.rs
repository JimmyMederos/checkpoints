//! A selection can start one quarantine. It cannot resume a stopped one,
//! approve another workspace, or act on anything already in quarantine.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::SystemTime;

use checkpoint_fs::PlatformRootedDir;
use checkpoint_workspace::policy::{self, PolicySource};
use checkpoint_workspace::protect::Project;
use checkpoint_workspace::reclaim::{self, Plan, ReclaimReport, StaleOptions, VcsReclaim};
use checkpoint_workspace::registry::{self, AdoptKind, AdoptRequest, Record, Registry, SessionEnd};

use super::error;
use crate::args::ParsedArgs;
use crate::mutations;
use crate::protect_verb::{as_command, new_project};
use crate::store::{resolve_store, CliError, OpenedStore, DEFAULT_STORE_DIR};
use crate::ws_reclaim_verbs::reclaim_registry;
use crate::ws_stale_verbs::{activity_checks, judge, Reason, DEFAULT_GRACE, STALE_PLAN};

fn changed() -> CliError {
    error(
        "ws/stale-changed",
        "the workspace or its registration changed. Review a new cleanup plan",
    )
}

fn clear(reasons: &[Reason]) -> Result<(), CliError> {
    if let Some(reason) = reasons.iter().find(|r| r.cannot_tell).or(reasons.first()) {
        return Err(error(reason.code, reason.message.clone()));
    }
    Ok(())
}

/// The registry, Git's id and the tree's marker must all say what the
/// selection said. In particular, never use adopt to claim a different
/// workspace that has come back at this path.
fn identity(
    registry: &Registry,
    project: &Project,
    tree: &Path,
    expected: Option<&Record>,
) -> Result<bool, CliError> {
    if !registry.list()?.matches_cleanup(tree, expected) {
        return Err(changed());
    }
    registry
        .cleanup_ownership(tree, &project.common, expected)
        .map_err(|why| error("cleanup/identity", why))
}

/// Use the ordinary first project save. A cleanup must not install a
/// starter .ckptignore, start a timer or enroll any other worktree.
fn prepare_store(
    project: &Project,
    store: &Path,
) -> Result<(OpenedStore, PlatformRootedDir), CliError> {
    let args = as_command(
        &ParsedArgs {
            command: "save".into(),
            ..Default::default()
        },
        store,
        &project.dir,
    );
    let actual = new_project(&args, &project.dir)?;
    if actual.dir != project.dir || actual.common != project.common {
        return Err(changed());
    }
    let main = PlatformRootedDir::open(&project.dir)?;
    let held = match fs::symlink_metadata(store) {
        Ok(m) if m.is_dir() => main.open_child_root(DEFAULT_STORE_DIR)?,
        Ok(_) => return Err(changed()),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let name = project
                .dir
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(changed)?;
            let root = main.create_private_child_root(DEFAULT_STORE_DIR)?;
            root.assert_path_binding(store)?;
            checkpoint_store::init_store(store, name, name, mutations::now_epoch_ms)?;
            root
        }
        Err(e) => return Err(e.into()),
    };
    held.assert_path_binding(store)?;
    let opened = resolve_store(&args)?;
    match reclaim::require_project_head(store) {
        Ok(()) => {}
        Err(e) if e.code == "ws/no-project-head" => {
            let exclusion = registry::exclude_store(store);
            if exclusion.tracked || exclusion.failed.is_some() {
                return Err(error(
                    "ws/cannot-tell",
                    exclusion
                        .failed
                        .unwrap_or_else(|| "Git tracks files in the checkpoint store".into()),
                ));
            }
            mutations::cmd_save(&args, &mut std::io::sink())?;
            reclaim::require_project_head(store)?;
        }
        Err(e) => return Err(e.into()),
    }
    held.assert_path_binding(store)?;
    Ok((opened, held))
}

// Claim and session writers take this lock before the account lock. Both
// cleanup modes take it before the final ownership check, even without a store.
pub(crate) fn lock_tree(tree: &Path) -> Result<fs::File, CliError> {
    // waits: Linux-only directory lock, always nonblocking.
    let lock = fs::File::open(tree)?;
    lock.try_lock()
        .map_err(|_| error("ws/busy", "cannot lock this worktree"))?;
    Ok(lock)
}

/// In-place output removal never creates a store, adopts a tree, changes
/// release state or takes a quarantine lock on the Git registration.
pub(super) fn in_place(
    project: &Project,
    tree: &Path,
    row: &super::Row,
    opts: super::Options,
    plan: &super::Plan,
) -> Result<super::Outcome, CliError> {
    let registry = Registry::open(project.dir.join(DEFAULT_STORE_DIR));
    let held = PlatformRootedDir::open(tree)?;
    let _tree_guard = lock_tree(tree)?;
    held.assert_path_binding(tree)?;
    plan.recheck_ownership(tree)?;
    let _guard = row
        .record
        .as_ref()
        .map(|r| crate::ws_reclaim_lock::hold_judged(&registry, r))
        .transpose()?;
    let marked = identity(&registry, project, tree, row.record.as_ref())?;
    if row.handoff() && !opts.handoff || !row.handoff() && !marked {
        return Err(changed());
    }
    let now = SystemTime::now();
    let before = row.facts.as_ref().ok_or_else(changed)?;
    if let Some(record) = row.record.as_ref().filter(|_| marked) {
        let mut judged = judge(
            &registry,
            record,
            opts.idle,
            !row.handoff(),
            opts.sudo_scan,
            now,
        );
        if opts.archive_output {
            super::archive::check_reclaim(&mut judged, opts, before);
        }
        clear(&judged.reasons)?;
        if judged.verdict() != "candidate" {
            return Err(changed());
        }
    } else {
        clear(&activity_checks(&registry, tree, opts.idle, opts.sudo_scan, now).1)?;
    }
    if opts.archive_output {
        let id = row.selection.as_deref().ok_or_else(changed)?;
        return super::archive::run(project, tree, &held, id, before, opts, plan)
            .map(super::Outcome::Archive);
    }
    Ok(super::Outcome::Trim(
        checkpoint_workspace::inventory::trim_output(project, tree, &held, &before.fingerprint)?,
    ))
}

pub(super) fn quarantine(
    project: &Project,
    tree: &Path,
    expected: Option<&Record>,
    opts: super::Options,
    handoff: bool,
    clean_only: bool,
    recheck: impl Fn() -> Result<Option<String>, CliError>,
) -> Result<ReclaimReport, CliError> {
    let super::Options {
        idle, sudo_scan, ..
    } = opts;
    let store = project.dir.join(DEFAULT_STORE_DIR);
    let held = PlatformRootedDir::open(tree)?;
    let _tree_guard = lock_tree(tree)?;
    held.assert_path_binding(tree)?;
    recheck()?;
    let registry = Registry::open(&store);
    let marked = identity(&registry, project, tree, expected)?;
    if !marked && !handoff {
        return Err(error(
            "cleanup/handoff-required",
            "this worktree needs an explicit --handoff",
        ));
    }
    if let Some(blocker) = reclaim::no_wait_left() {
        return Err(blocker.refuse("The worktree was left in place").into());
    }
    // Refuse unsafe history or activity before making a first project
    // save, and again before adoption in case that save took some time.
    let check_handoff = || -> Result<(), CliError> {
        if expected.is_some_and(|r| r.session.is_some()) {
            return Err(changed());
        }
        clear(&activity_checks(&registry, tree, idle, sudo_scan, SystemTime::now()).1)?;
        let facts = reclaim::vcs::probe(tree);
        if let Some(blocker) = reclaim::vcs_blockers(&facts, false).first() {
            return Err(blocker.refuse("The worktree was left in place").into());
        }
        if !matches!(facts, VcsReclaim::Git(g) if g.linked && g.common_dir == project.common) {
            return Err(changed());
        }
        Ok(())
    };
    if !marked && reclaim::require_project_head(&store).is_err() {
        check_handoff()?;
    }
    let (opened, store_hold) = prepare_store(project, &store)?;
    let registry = reclaim_registry(&opened.root, true)?;
    let _run = registry.stale_run_lock()?;
    let lock = expected
        .map(|r| crate::ws_reclaim_lock::hold_judged(&registry, r))
        .transpose()?;
    if recheck()? != policy::resolve(tree, &store)?.hash {
        return Err(error(
            "ws/policy-changed",
            "the rescue policy differs from the preview",
        ));
    }
    held.assert_path_binding(tree)?;
    store_hold.assert_path_binding(&store)?;
    if identity(&registry, project, tree, expected)? != marked {
        return Err(changed());
    }
    let mut record = match expected {
        Some(r) if marked => r.clone(),
        _ => {
            check_handoff()?;
            let result = registry.adopt_for_cleanup(
                AdoptRequest {
                    tree,
                    name: None,
                    project_id: opened.config.project_id(),
                },
                &held,
                &project.common,
                expected,
            )?;
            let r = result.record;
            let agreed = match (expected, result.kind) {
                (None, AdoptKind::Registered) => r.session.is_none() && r.released_at.is_none(),
                (Some(old), AdoptKind::MarkerRepaired) => {
                    r.workspace_id == old.workspace_id
                        && r.marker_nonce == old.marker_nonce
                        && r.released_at == old.released_at
                        && r.session == old.session
                }
                _ => false,
            };
            if !agreed {
                return Err(changed());
            }
            r
        }
    };
    let _lock = match lock {
        Some(lock) => lock,
        None => crate::ws_reclaim_lock::hold_judged(&registry, &record)?,
    };
    let judged = judge(
        &registry,
        &record,
        idle,
        !handoff,
        sudo_scan,
        SystemTime::now(),
    );
    clear(&judged.reasons)?;
    if judged.verdict() != "candidate" {
        return Err(changed());
    }
    // A one-time handoff never sets released_at. If a release already
    // exists, the engine still honors a concurrent ws release --undo.
    let released_only = !handoff || record.released_at.is_some();
    if released_only && record.released_at.is_none() {
        let unit = judged.ended_session.as_deref().ok_or_else(changed)?;
        if registry.end_session(&record.workspace_id, unit)? != SessionEnd::Released {
            return Err(changed());
        }
        let now = registry.resolve(&record.workspace_id)?;
        record.released_at.clone_from(&now.released_at);
        record.session = None;
        if record != now || record.released_at.is_none() {
            return Err(changed());
        }
    }
    let plan = reclaim::plan(&registry, record.clone(), &STALE_PLAN)?;
    let Plan::Fresh(fresh) = &plan else {
        return Err(changed());
    };
    if fresh.resumed_in_place
        || !matches!(&fresh.vcs, VcsReclaim::Git(g) if g.linked && g.common_dir == project.common)
    {
        return Err(changed());
    }
    let status = fresh.status.as_ref().ok_or_else(changed)?;
    if matches!(
        status.policy.source,
        PolicySource::Tree | PolicySource::Project
    ) && !status.classification.ignored_roots.is_empty()
    {
        return Err(error(
            "cleanup/exclusions",
            ".ckptignore leaves data outside the rescue",
        ));
    }
    if recheck()? != status.policy.hash {
        return Err(error(
            "ws/policy-changed",
            "the rescue policy differs from the preview",
        ));
    }
    held.assert_path_binding(tree)?;
    store_hold.assert_path_binding(&store)?;
    if !identity(&registry, project, tree, Some(&record))? {
        return Err(changed());
    }
    let stale = StaleOptions {
        grace: DEFAULT_GRACE,
        idle,
        released_only,
        sudo_scan,
    };
    let ident = reclaim::identity_from(opened.config.project_id(), opened.config.root_id());
    let start = if clean_only {
        reclaim::quarantine_clean
    } else {
        reclaim::quarantine
    };
    Ok(start(&registry, &ident, plan, &stale)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use checkpoint_testdir::TestDir;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn repo() -> (TestDir, Project) {
        let tmp = TestDir::new("ckpt-selected");
        let dir = tmp.join("project");
        fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| {
            let result = Command::new("git")
                .env_clear()
                .env("HOME", tmp.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .current_dir(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        };
        git(&["init", "-qb", "main"]);
        fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
        git(&["add", "Cargo.toml"]);
        git(&["commit", "-qm", "base"]);
        git(&["worktree", "add", "-qb", "agent", "../agent"]);
        let common = dir.join(".git");
        (tmp, Project { dir, common })
    }

    #[test]
    fn first_save_is_private_and_does_not_change_policy_or_enroll_a_tree() {
        let (tmp, project) = repo();
        let store = project.dir.join(DEFAULT_STORE_DIR);
        prepare_store(&project, &store).unwrap();
        reclaim::require_project_head(&store).unwrap();
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!project.dir.join(".ckptignore").exists());
        assert!(!tmp.join("agent").join(registry::MARKER_FILE).exists());
        assert!(Registry::open(&store).list().unwrap().records.is_empty());
    }

    #[test]
    fn handoff_does_not_repair_a_marker_that_appeared_after_inspection() {
        let (tmp, project) = repo();
        let tree = tmp.join("agent");
        let store = project.dir.join(DEFAULT_STORE_DIR);
        let (opened, _) = prepare_store(&project, &store).unwrap();
        let registry = Registry::open(&store);
        let held = PlatformRootedDir::open(&tree).unwrap();
        assert!(!identity(&registry, &project, &tree, None).unwrap());
        let marker = tree.join(registry::MARKER_FILE);
        fs::write(&marker, "unrecognized").unwrap();
        let request = AdoptRequest {
            tree: &tree,
            name: None,
            project_id: opened.config.project_id(),
        };
        let err = registry
            .adopt_for_cleanup(request, &held, &project.common, None)
            .unwrap_err();
        assert_eq!(err.code, "ws/stale-changed");
        assert_eq!(fs::read_to_string(marker).unwrap(), "unrecognized");
        assert!(registry.list().unwrap().records.is_empty());
    }

    #[test]
    fn handoff_by_git_id_preserves_identity_without_granting_a_release() {
        let (tmp, project) = repo();
        let tree = tmp.join("agent");
        let store = project.dir.join(DEFAULT_STORE_DIR);
        let (opened, _) = prepare_store(&project, &store).unwrap();
        let registry = Registry::open(&store);
        let held = PlatformRootedDir::open(&tree).unwrap();
        let request = AdoptRequest {
            tree: &tree,
            name: None,
            project_id: opened.config.project_id(),
        };
        let old = registry.adopt(request).unwrap().record;
        fs::remove_file(tree.join(registry::MARKER_FILE)).unwrap();
        assert!(!identity(&registry, &project, &tree, Some(&old)).unwrap());
        let adopted = registry
            .adopt_for_cleanup(request, &held, &project.common, Some(&old))
            .unwrap();
        assert_eq!(adopted.kind, AdoptKind::MarkerRepaired);
        assert_eq!(old.workspace_id, adopted.record.workspace_id);
        assert!(identity(&registry, &project, &tree, Some(&adopted.record)).unwrap());
        assert!(adopted.record.released_at.is_none());
    }

    #[test]
    fn withdrawn_release_between_inspections_stops_the_quarantine() {
        let (tmp, project) = repo();
        let tree = tmp.join("agent");
        let store = project.dir.join(DEFAULT_STORE_DIR);
        let (opened, _) = prepare_store(&project, &store).unwrap();
        let registry = Registry::open(&store);
        let adopted = registry
            .adopt(AdoptRequest {
                tree: &tree,
                name: None,
                project_id: opened.config.project_id(),
            })
            .unwrap();
        let id = &adopted.record.workspace_id;
        let record = registry.set_released(id, true).unwrap();
        let second = Cell::new(false);
        let err = quarantine(
            &project,
            &tree,
            Some(&record),
            super::super::Options {
                idle: std::time::Duration::ZERO,
                sudo_scan: false,
                handoff: false,
                output_only: false,
                archive_output: false,
                recommend: false,
            },
            false,
            false,
            || {
                if second.replace(true) {
                    registry.set_released(id, false)?;
                }
                Ok(None)
            },
        )
        .unwrap_err();
        assert_eq!(err.checkpoint().unwrap().code, "ws/stale-changed");
        assert!(registry.resolve(id).unwrap().released_at.is_none());
        assert!(tree.join("Cargo.toml").is_file());
    }
}
