//! A linked worktree's restore through the atomic registration (H142, H155;
//! design section 4: "Restore uses the same table"): the rescue staged and
//! verified in private (S), a private admin directory built (P, its index
//! from `git read-tree <head>`), the gitfile and the marker written while
//! the tree is private, P published by a no-replace rename, then the tree
//! placed under the sentinel protocol, the record ready, and the lock last.
//! No `git worktree add`, no `repair`. "Drop R" here is "put the record
//! back to `reclaimed`"; the rescue is never touched.

use super::git::Attach;
use super::*;
use crate::register::admin::{self, HeadSpec};
use crate::register::engine::{self, Journal, Seams, Spec, Verb};
use crate::register::evidence::{self, Planned, Target};
use crate::register::resume::{self, Next, Stop};
use crate::registry::RegisterInfo;

/// The seams of `ws restore`'s registration (a restore makes no branch).
pub(super) const SEAMS: Seams = Seams {
    branching: None,
    branch_made: None,
    registering: "ws-restore:registering-recorded",
    published: "ws-restore:published",
    sentinel: "ws-restore:sentinel-written",
    placing: "ws-restore:placing-recorded",
    renamed: "ws-restore:renamed-unrecorded",
    placed: "ws-restore:placed-recorded",
};

impl Journal for Run<'_> {
    fn phase(&self) -> String {
        self.op.phase.clone()
    }

    fn register(&self) -> RegisterInfo {
        self.op.register.clone().unwrap_or_else(|| RegisterInfo {
            private: String::new(),
            wid: String::new(),
            manifest: Vec::new(),
        })
    }

    fn record(
        &mut self,
        phase: &str,
        register: Option<RegisterInfo>,
    ) -> Result<(), CheckpointError> {
        self.op.phase = phase.to_string();
        if let Some(info) = register {
            self.op.register = Some(info);
        }
        self.record_op()
    }
}

fn head_spec(attach: &Attach) -> HeadSpec {
    match &attach.branch {
        Some(b) => HeadSpec::Branch(b.clone()),
        None => HeadSpec::Detached(attach.head.clone()),
    }
}

/// The current attempt's staging container (the last one the record names).
fn staging_of(op: &RestoreInfo, parent: &Path) -> PathBuf {
    op.staging
        .last()
        .map(PathBuf::from)
        .unwrap_or_else(|| parent.join(format!("{STAGING_PREFIX}none")))
}

fn stopped(name: &str, stop: Stop) -> CheckpointError {
    match stop {
        Stop::Unanswered(why) => engine::unanswered(Verb::Restore, &why),
        Stop::BranchInUse(other) => refusal(
            "ws/restore-branch-in-use",
            format!(
                "the branch is checked out in another worktree ({}); git keeps a branch to one \
                 worktree, so the restore does not publish its own. Nothing was changed: `ckpt \
                 ws restore {name} --abandon` lets go of it",
                other.display()
            ),
            JsonObject::new(),
        ),
        Stop::PlacingBlocked => refusal(
            "ws/restore-placing-blocked",
            format!(
                "the restored tree was being placed and its target is taken meanwhile; nothing \
                 was touched. Move what is there, then `ckpt ws restore {name} --yes` again"
            ),
            JsonObject::new(),
        ),
        Stop::BranchLocked(lock) => refusal(
            "ws/restore-git-unanswered",
            format!("a git lock is in the way ({})", lock.display()),
            JsonObject::new(),
        ),
    }
}

fn not_ours(name: &str, why: &str) -> CheckpointError {
    refusal(
        "ws/restore-not-ours",
        format!(
            "{why}; nothing was touched, and the restore cannot finish it: `ckpt ws restore \
             {name} --abandon` lets go of it and keeps the files as they are"
        ),
        JsonObject::new(),
    )
}

impl Run<'_> {
    fn lock(&self) -> String {
        format!("ckpt {}", self.op.marker_nonce)
    }

    fn target_state(&self) -> Target {
        if evidence::is_symlink(&self.plan.target) {
            Target::Other
        } else if is_placed(&self.plan.target, self.id(), &self.op) {
            Target::Ours
        } else if std::fs::symlink_metadata(&self.plan.target).is_ok() {
            Target::Other
        } else {
            Target::Absent
        }
    }

    /// The evidence for this operation (design section 4).
    fn judge(
        &self,
        attach: &Attach,
    ) -> Result<(evidence::Evidence, RegisterInfo), CheckpointError> {
        let info = Journal::register(self);
        let staging = staging_of(&self.op, &self.parent_path()?);
        let lock = self.lock();
        let planned = Planned {
            common: &attach.common_dir,
            target: &self.plan.target,
            staging: &staging,
            lock: &lock,
            commit: &attach.head,
            head: head_spec(attach),
            branch: attach.branch.as_deref(),
            new_branch: false,
            register: &info,
        };
        Ok((
            evidence::gather(&planned, &self.op.phase, self.target_state()),
            info,
        ))
    }

    /// The restore of a linked worktree, fresh or resumed.
    pub(super) fn attached(mut self, attach: Attach) -> Result<RestoreReport, CheckpointError> {
        let name = self.plan.record.name.clone();
        let common = attach.common_dir.clone();
        let lock = self.lock();
        if self.op.register.is_none() {
            let target_name = self.target_name()?;
            self.op.register = Some(RegisterInfo {
                private: admin::private_path(
                    &common,
                    &format!(".ckpt-restore-{}-{}", self.id(), self.op.op),
                )
                .to_string_lossy()
                .into_owned(),
                wid: admin::free_id(&common, &target_name),
                manifest: Vec::new(),
            });
            self.record_op()?;
        }
        let mut next = Next::Restart;
        if self.plan.resume.is_some() {
            let (ev, info) = self.judge(&attach)?;
            let staging = staging_of(&self.op, &self.parent_path()?);
            let planned = Planned {
                common: &common,
                target: &self.plan.target,
                staging: &staging,
                lock: &lock,
                commit: &attach.head,
                head: head_spec(&attach),
                branch: attach.branch.as_deref(),
                new_branch: false,
                register: &info,
            };
            next = match resume::next(&ev, &planned) {
                Next::Stop(stop) => return Err(stopped(&name, stop)),
                Next::NotOurs(why) => return Err(not_ours(&name, &why)),
                Next::Restart => {
                    if let Some(found) = ev.admin() {
                        let taken = admin::unpublish(
                            &common,
                            found,
                            Path::new(&info.private),
                            &info.manifest,
                        )
                        .map_err(|why| {
                            refusal("ws/restore-git-unfinished", why, JsonObject::new())
                        })?;
                        if !taken {
                            return Err(not_ours(
                                &name,
                                &format!(
                                    "the worktree registration {} this restore published has \
                                     been used or changed since (H165)",
                                    found.display()
                                ),
                            ));
                        }
                    }
                    Next::Restart
                }
                other => other,
            };
        }
        if next == Next::Restart {
            // Steps 1 and 2, all private: a new staging attempt (an earlier
            // one is named, never removed for you), P built again.
            let info = Journal::register(&self);
            admin::remove_private(Path::new(&info.private))
                .map_err(|why| refusal("ws/restore-git-unfinished", why, JsonObject::new()))?;
            if let Err(err) = self.stage() {
                return Err(self.abandon(err));
            }
            self.build_private(&attach)?;
            let tree = staging_of(&self.op, &self.parent_path()?).join("tree");
            let failed = |why: String| refusal("ws/restore-git-unfinished", why, JsonObject::new());
            admin::write_gitfile(&tree, &common, &info.wid).map_err(failed)?;
            admin::exclude_marker(&common).map_err(failed)?;
            next = Next::Publish;
        }
        let staging = staging_of(&self.op, &self.parent_path()?);
        let target = self.plan.target.clone();
        let spec = Spec {
            verb: Verb::Restore,
            common: &common,
            target: &target,
            staging: &staging,
            commit: &attach.head,
            head: head_spec(&attach),
            new_branch: None,
            seams: &SEAMS,
        };
        if next == Next::Publish {
            let found = engine::publish(&spec, &mut self)?;
            next = Next::Place(found);
        }
        if let Next::Adopt(found) = &next {
            engine::adopt(&spec, &mut self, found)?;
            next = Next::Place(found.clone());
        }
        if let Next::Place(found) = &next {
            // The staged tree is let go of by this run's handles first: the
            // placement goes through its own.
            self.staging = None;
            engine::place(&spec, &mut self)?;
            next = Next::Finish(found.clone());
        }
        if let Next::Finish(_) = &next {
            engine::clear_staging(&spec)?;
        }
        self.check_placed()?;
        let git = GitOutcome {
            kind: "attached",
            detail: format!(
                "registered with {} again {}",
                common.display(),
                match &attach.branch {
                    Some(branch) => format!("on branch {branch} at {}", short(&attach.head)),
                    None => format!("detached at {}", short(&attach.head)),
                }
            ),
            commands: Vec::new(),
        };
        self.write_ready(git, Vec::new())
    }

    /// Step 1: P, its index from the recorded commit; the main worktree's
    /// `config.worktree` copied when `extensions.worktreeConfig` is on.
    fn build_private(&self, attach: &Attach) -> Result<(), CheckpointError> {
        let info = Journal::register(self);
        let worktree_config = match crate::register::gitio::config_get(
            &attach.common_dir,
            "extensions.worktreeconfig",
        ) {
            crate::register::gitio::Answer::Yes(v) if v == "true" => {
                Some(attach.common_dir.join("config.worktree"))
            }
            crate::register::gitio::Answer::Unknown(why) => {
                return Err(engine::unanswered(Verb::Restore, &why))
            }
            _ => None,
        };
        admin::build_private(&admin::Build {
            common: &attach.common_dir,
            private: Path::new(&info.private),
            target: &self.plan.target,
            head: head_spec(attach),
            commit: &attach.head,
            lock: &self.lock(),
            worktree_config,
        })
        .map_err(|why| {
            refusal(
                "ws/restore-git-unfinished",
                format!(
                    "building the restore's private registration failed ({why}); nothing was \
                     published. The record stays `restoring`: `ckpt ws restore {} --yes` tries \
                     again",
                    self.plan.record.name
                ),
                JsonObject::new(),
            )
        })
    }
}

/// `ws restore --abandon` of a restore that was publishing a registration
/// (the same table as `ws new --abandon`, R3.1): before anything may have
/// been public, P goes and a pristine published admin directory is taken
/// back; after, nothing is deleted: the staged tree is placed if its target
/// is free, ckpt's own lock and marker are removed, the rest is described.
/// Staging containers are named, never removed for you. What is left, in
/// words.
pub(super) fn abandon_attached(
    record: &Record,
    op: &RestoreInfo,
) -> Result<Vec<String>, CheckpointError> {
    let Some(info) = &op.register else {
        return Ok(Vec::new());
    };
    let Some(git) = record.reclaim.as_ref().and_then(|i| i.git.as_ref()) else {
        return Ok(Vec::new());
    };
    let (Some(common), Some(head)) = (git.common_dir.as_deref(), git.head.as_deref()) else {
        return Ok(Vec::new());
    };
    let common = PathBuf::from(common);
    let target = PathBuf::from(&op.target);
    let parent = target.parent().unwrap_or(&target).to_path_buf();
    let staging = staging_of(op, &parent);
    let lock = format!("ckpt {}", op.marker_nonce);
    let head_spec = match &git.branch {
        Some(b) => HeadSpec::Branch(b.clone()),
        None => HeadSpec::Detached(head.to_string()),
    };
    let planned = Planned {
        common: &common,
        target: &target,
        staging: &staging,
        lock: &lock,
        commit: head,
        head: head_spec,
        branch: git.branch.as_deref(),
        new_branch: false,
        register: info,
    };
    let placed = if is_placed(&target, &record.workspace_id, op) {
        Target::Ours
    } else if std::fs::symlink_metadata(&target).is_ok() {
        Target::Other
    } else {
        Target::Absent
    };
    let ev = evidence::gather(&planned, &op.phase, placed);
    let plan = resume::abandon(&ev, &planned);
    if let Some(why) = plan.stop {
        return Err(engine::unanswered(Verb::Restore, &why));
    }
    let failed = |why: String| refusal("ws/restore-git-unfinished", why, JsonObject::new());
    let mut notes = Vec::new();
    if plan.place_staged {
        if let (Ok(dir), Some(sname), Some(tname)) = (
            PlatformRootedDir::open(&parent),
            staging.file_name().and_then(|n| n.to_str()),
            target.file_name().and_then(|n| n.to_str()),
        ) {
            dir.rename_noreplace(&format!("{sname}/tree"), tname)?;
            let _ = dir.sync_directory("");
            notes.push(format!(
                "the placement an earlier run began was finished: the files are at {}",
                target.display()
            ));
        }
    }
    if let Some(found) = &plan.unpublish {
        if !admin::unpublish(&common, found, Path::new(&info.private), &info.manifest)
            .map_err(failed)?
        {
            let _ = admin::release_lock(found, &lock);
        }
    }
    for found in &plan.release {
        if let Err(why) = admin::release_lock(found, &lock) {
            return Err(refusal(
                "ws/restore-git-unfinished",
                format!(
                    "ckpt could not remove its own lock from {} ({why}), so the restore is kept \
                     `restoring` (no lock outlives the record that names it): `{}` removes it, \
                     then `ckpt ws restore {} --abandon` again",
                    found.display(),
                    admin::release_lock_command(found),
                    record.name
                ),
                JsonObject::new(),
            ));
        }
    }
    admin::remove_private(Path::new(&info.private)).map_err(failed)?;
    if let Ok(dir) = PlatformRootedDir::open(&parent) {
        if let Some(sname) = staging.file_name().and_then(|n| n.to_str()) {
            if matches!(dir.metadata(&format!("{sname}/tree")), Ok(None)) {
                let _ = dir.remove_entry(&format!("{sname}/{}", evidence::SENTINEL));
                let _ = dir.remove_empty_dir(sname);
            }
        }
    }
    for tree in [target.clone(), staging.join("tree")] {
        if let Ok(dir) = PlatformRootedDir::open(&tree) {
            if matches!(read_marker_at(&dir), Ok(Some(m)) if m.workspace_id == record.workspace_id && m.marker_nonce == op.marker_nonce)
            {
                let _ = dir.remove_entry(crate::registry::MARKER_FILE);
                notes.push(format!(
                    "{} is kept as plain files; nothing in it was removed but ckpt's own marker",
                    tree.display()
                ));
            }
        }
    }
    notes.extend(plan.describe);
    Ok(notes)
}
