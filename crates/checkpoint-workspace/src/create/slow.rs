//! The slow path's step 2 (design section 3): git does the checkout, with
//! the repository's conversions and filters, into this run's private
//! staging, through the private admin directory P: `GIT_DIR=P
//! GIT_WORK_TREE=S/tree git read-tree -u --reset <commit>`. No `git
//! worktree add` runs; nothing is public before the tree is whole and
//! registered (H157, H163, H165).

use super::*;
#[cfg(target_os = "macos")]
use crate::register::engine::Journal;

/// S/tree, the slow checkout, made in a new private staging container.
pub(super) fn build_slow(run: &mut Run<'_>) -> Result<(), CheckpointError> {
    #[cfg(not(target_os = "macos"))]
    if run.plan.make_parent {
        let parent = run.parent_path();
        if let Err(err) = std::fs::create_dir(&parent) {
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(fail(
                    "ws/new-no-parent",
                    format!("cannot create {}: {err}", parent.display()),
                ));
            }
        }
        admit_parent(&parent)?;
        #[cfg(windows)]
        {
            run.plan.make_parent = false;
            windows::hold_parent(run);
        }
    }
    let parent_path = run.parent_path();
    #[cfg(not(target_os = "macos"))]
    let parent = PlatformRootedDir::open(&parent_path)?;
    #[cfg(target_os = "macos")]
    let parent = run.darwin().parent(run.plan.make_parent)?;
    let sname = run
        .staging_name()
        .ok_or_else(|| fail("ws/new-staging", "the record names no staging directory"))?;
    // Private from its first instant (Windows: owned by the user, with a
    // protected access list for the user and SYSTEM only; HAZARDS W28).
    let container = parent.create_private_child_root(&sname);
    let container = container.map_err(|err| {
        fail(
            "ws/new-staging",
            format!(
                "cannot create {}: {}",
                parent_path.join(&sname).display(),
                err.message
            ),
        )
    })?;
    #[cfg(not(target_os = "macos"))]
    parent.chmod_dir(&sname, 0o700)?;
    // Held from before git writes anything, so the barrier below reports a
    // writeback error met by git's checkout too (as H132's review found).
    let tree = container.create_workspace_tree_root("tree")?;
    let private = PathBuf::from(&run.register_info().private);
    #[cfg(target_os = "macos")]
    {
        let auth = run
            .darwin
            .as_mut()
            .expect("fresh run holds its Darwin authorities");
        auth.parent = Some(parent);
        auth.staging = Some(container);
        auth.tree = Some(tree.try_clone()?);
        run.check_authorities(false)?;
    }
    let tree_path = parent_path.join(&sname).join("tree");
    #[cfg(not(target_os = "macos"))]
    let settings: [&str; 0] = [];
    // git takes the tree's path: it must lead to the held tree, and git
    // gets that tree's volume's case rule, or nothing is checked out.
    #[cfg(target_os = "macos")]
    let settings = {
        checkpoint_format::seam::pause_point("ws-new:darwin-before-checkout");
        // P (git's GIT_DIR) and every directory above the tree, each at its
        // name, then the tree's own path.
        run.check_authorities(false)?;
        [run.darwin().checkout_case_rule(&tree_path)?]
    };
    crate::register::admin::checkout(
        &run.plan.common_dir,
        &private,
        &tree_path,
        &run.plan.commit,
        &settings,
    )
    .map_err(|why| {
        fail(
            "ws/new-git-failed",
            if cfg!(target_os = "macos") {
                format!(
                    "git's checkout of {} into private staging failed ({why}). {}",
                    short(&run.plan.commit),
                    INTERRUPTED_ON_MACOS,
                )
            } else if cfg!(windows) {
                format!(
                    "git's checkout of {} into this run's private staging failed ({why}); \
                     nothing was published",
                    short(&run.plan.commit)
                )
            } else {
                format!(
                    "git's checkout of {} into this run's private staging failed ({why}); \
                     nothing was published. {} builds it again, `--abandon` removes it",
                    short(&run.plan.commit),
                    crate::reclaim::new_command(
                        run.registry.store(),
                        &run.record.name,
                        "--continue"
                    )
                )
            },
        )
    })?;
    #[cfg(target_os = "macos")]
    run.check_authorities(false)?;
    // `--sync`: one barrier before anything is published from the tree, as
    // on the fast path. Without it the record says the tree was never
    // synced, and a resume in another boot builds it again (H168).
    #[cfg(windows)]
    if run.plan.request.durability == Durability::Durable {
        // Every file by itself: no call flushes a volume for a plain account.
        drop((tree, container, parent));
        windows::sync_tree(run)?;
    }
    #[cfg(not(windows))]
    if run.plan.request.durability == Durability::Durable {
        let synced = tree.sync_filesystem().map_err(|err| {
            fail(
                "ws/new-not-durable",
                format!(
                    "the new tree could not be made durable ({}); it was not placed",
                    err.message
                ),
            )
        })?;
        // The record already says `tree_synced`; a platform with no
        // barrier (`Ok(false)`) must not leave it saying so of a tree
        // that was never synced.
        if !synced {
            return Err(fail(
                "ws/new-not-durable",
                "this platform has no filesystem barrier, so the new tree could not be made \
                 durable (--sync); it was not placed"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// The record becomes `ready`: a barrier, since ckpt's lock is removed from
/// the registration after it (lost, with the lock gone, a resume could not
/// find the registration as the run's). Under the run's own workspace lock,
/// as every phase of the run (`Registry::update_own_creating`).
pub(super) fn ready(run: &Run<'_>, checkpoint: Option<String>) -> Result<Record, CheckpointError> {
    let op = run.create().op.clone();
    let policy = crate::policy::effective_hash(&run.plan.target, &run.plan.request.store);
    let now = now_iso();
    let (record, ()) = run.registry.update_own_creating(
        &run.store_authority()?,
        &run.record.workspace_id,
        &op,
        true,
        |r| {
            r.state = STATE_READY.to_string();
            r.policy_hash = policy.clone();
            r.last_seen_at = now.clone();
            if checkpoint.is_some() {
                r.base_checkpoint = checkpoint.clone();
            }
            if let Some(c) = r.create.as_mut() {
                c.phase = CREATE_DONE.to_string();
                c.finished_at = Some(now.clone());
                c.staging = None;
                c.git_temp = None;
            }
            Ok(())
        },
    )?;
    Ok(record)
}
