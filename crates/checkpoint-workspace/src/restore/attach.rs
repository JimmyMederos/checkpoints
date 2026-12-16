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
use crate::register::gitio::Answer;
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
        if phase == crate::registry::PHASE_PLACED {
            return with_reserve(|| self.record_op());
        }
        self.record_op()
    }

    fn check_place(&self) -> Result<(), CheckpointError> {
        if let Some(parent) = &self.parent {
            self.still_there(parent)?;
        }
        self.unshared()
    }

    fn replaces_an_empty_folder(&self) -> bool {
        self.plan.target_state == TargetState::EmptyDir
    }
}

fn head_spec(attach: &Attach) -> HeadSpec {
    match &attach.branch {
        Some(b) => HeadSpec::Branch(b.clone()),
        None => HeadSpec::Detached(attach.head.clone()),
    }
}

/// Verify the private registration and each attempt container before using
/// any path from the interrupted operation.
pub(super) fn check_staging_paths(
    record: &Record,
    op: &RestoreInfo,
) -> Result<(), CheckpointError> {
    if !admin::is_hex_id(&op.op) {
        return Err(fail(
            "ws/restore-staging-unavailable",
            "the recorded restore operation id is invalid",
            record,
        ));
    }
    if let Some(info) = &op.register {
        let common = record
            .reclaim
            .as_ref()
            .and_then(|r| r.git.as_ref())
            .and_then(|git| git.common_dir.as_deref())
            .ok_or_else(|| {
                fail(
                    "ws/restore-git-unfinished",
                    "the private registration has no repository",
                    record,
                )
            })?;
        admin::check_private_path(
            Path::new(common),
            STAGING_PREFIX,
            &record.workspace_id,
            &op.op,
            &info.private,
        )
        .map_err(|why| fail("ws/restore-git-unfinished", why, record))?;
    }
    let prefix = format!("{STAGING_PREFIX}{}-", record.workspace_id);
    for staging in op.staging.iter().chain(&op.staging_left) {
        let path = Path::new(staging);
        let attempt = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(&prefix));
        // One that is not beside the target is another attempt's: it is named,
        // and nothing is done with it (H195).
        if !path.is_absolute() || !attempt.is_some_and(admin::is_attempt_id) {
            return Err(fail(
                "ws/restore-staging-unavailable",
                "the recorded staging path does not match this restore",
                record,
            ));
        }
    }
    Ok(())
}

/// The container's folder is the target's. On Windows letter case is not part
/// of it: a run takes over what an earlier one recorded under another spelling.
fn beside(container: Option<&Path>, target: Option<&Path>) -> bool {
    match (container, target) {
        (Some(a), Some(b)) if cfg!(windows) => checkpoint_fs::ntfs::same_path(a, b),
        (a, b) => a == b,
    }
}

/// Is `container` one that was made for a restore to `target`? An operation
/// can also name those of earlier attempts that went somewhere else.
pub(super) fn is_for(container: &str, target: &str) -> bool {
    beside(Path::new(container).parent(), Path::new(target).parent())
}

/// The current attempt's staging container: the last one of this operation's
/// (an older ckpt's record has those of others in the same list, also beside
/// other targets).
pub(super) fn staging_of(op: &RestoreInfo, parent: &Path) -> PathBuf {
    op.staging
        .iter()
        .rfind(|path| is_for(path, &op.target))
        .map(PathBuf::from)
        .unwrap_or_else(|| parent.join(format!("{STAGING_PREFIX}none")))
}

fn stopped(store: &Path, record: &Record, stop: Stop) -> CheckpointError {
    match stop {
        Stop::Unanswered(why) => engine::unanswered(Verb::Restore, &why),
        Stop::BranchInUse(other) => refusal(
            "ws/restore-branch-in-use",
            format!(
                "the branch is checked out in another worktree ({}); git keeps a branch to one \
                 worktree, so the restore does not publish its own. Nothing was changed: {} lets \
                 go of it",
                other.display(),
                advice::restore_command(store, record, &["--abandon"])
            ),
            JsonObject::new(),
        ),
        Stop::PlacingBlocked => refusal(
            "ws/restore-placing-blocked",
            format!(
                "the restored tree was being placed and its target is taken meanwhile; nothing \
                 was touched. Move what is there, then {} again; {} lets go of it",
                advice::restore_command(store, record, &["--yes"]),
                advice::restore_command(store, record, &["--abandon"])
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

fn not_ours(store: &Path, record: &Record, why: &str) -> CheckpointError {
    refusal(
        "ws/restore-not-ours",
        format!(
            "{why}; nothing was touched, and the restore cannot finish it: {} lets go of it and \
             keeps the files as they are",
            advice::restore_command(store, record, &["--abandon"])
        ),
        JsonObject::new(),
    )
}

impl Run<'_> {
    fn lock(&self) -> String {
        format!("ckpt {}", self.op.marker_nonce)
    }

    fn target_state(&self) -> Result<Target, CheckpointError> {
        Ok(if evidence::is_symlink(&self.plan.target) {
            Target::Other
        } else if is_placed(&self.plan.target, self.id(), &self.op)? {
            Target::Ours
        } else if self.is_free()? {
            Target::Absent
        } else {
            Target::Other
        })
    }

    /// The tree can go to the target: nothing is there, or the empty folder
    /// that the plan said it replaces.
    fn is_free(&self) -> Result<bool, CheckpointError> {
        let target = &self.plan.target;
        let there = crate::staging::there(target).map_err(|err| {
            refusal(
                "ws/path-unreadable",
                format!("{} cannot be looked at: {err}", target.display()),
                JsonObject::new(),
            )
        })?;
        Ok(!there || (self.replaces_an_empty_folder() && is_empty_folder(target)))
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
            evidence::gather(&planned, &self.op.phase, self.target_state()?),
            info,
        ))
    }

    /// Ask the decider about the restore as it is now; its stops and
    /// not-ours answers are refusals.
    fn decide(
        &self,
        attach: &Attach,
    ) -> Result<(Next, evidence::Evidence, RegisterInfo), CheckpointError> {
        let (ev, info) = self.judge(attach)?;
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
        let record = &self.plan.record;
        match resume::next(&ev, &planned) {
            Next::Stop(stop) => Err(stopped(&self.store, record, stop)),
            Next::NotOurs(why) => Err(not_ours(&self.store, record, &why)),
            next => Ok((next, ev, info)),
        }
    }

    /// The restore of a linked worktree, fresh or resumed.
    pub(super) fn attached(mut self, attach: Attach) -> Result<RestoreReport, CheckpointError> {
        let common = attach.common_dir.clone();
        // One that began without Git has no registration to look for.
        let began = self.op.register.is_some();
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
            crash_point("ws-restore:registration-named-nothing-staged");
        }
        let mut next = Next::Restart;
        if began {
            let (decided, ev, info) = self.decide(&attach)?;
            next = match decided {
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
                                &self.store,
                                &self.plan.record,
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
            admin::remove_private(&common, Path::new(&info.private))
                .map_err(|why| refusal("ws/restore-git-unfinished", why, JsonObject::new()))?;
            if let Err(err) = self.stage() {
                return Err(self.abandon(err));
            }
            if let Err(err) = self.prepared(&attach) {
                return Err(self.undone(&common, err));
            }
            pause_point("ws-restore:prepared-before-publication");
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
        // Asked again before Git hears of the place, on every way there: what is
        // published names it.
        if matches!(next, Next::Publish | Next::Adopt(_) | Next::Place(_)) {
            if let Err(err) = self.same_place().and_then(|()| self.unshared()) {
                return Err(self.undone(&common, err));
            }
        }
        // The last moment at which nothing of the restore has to stay when the
        // target was taken meanwhile.
        if cfg!(not(windows)) && next == Next::Publish && !self.is_free()? {
            let err = self.appeared(self.what_appeared());
            return Err(self.undone(&common, err));
        }
        // Publication, adoption and placement never lead to ready by
        // themselves: once the tree is placed the decider is asked again,
        // and only its `Finish` goes on (finding 1).
        let placing = match &next {
            Next::Publish => {
                if let Err(err) = engine::publish(&spec, &mut self) {
                    return Err(self.undone(&common, err));
                }
                true
            }
            Next::Adopt(found) => {
                engine::adopt(&spec, &mut self, found)?;
                true
            }
            Next::Place(_) => true,
            _ => false,
        };
        if placing {
            // The staged tree is let go of by this run's handles first: the
            // placement goes through its own.
            self.staging = None;
            engine::place(&spec, &mut self)?;
            next = with_reserve(|| self.decide(&attach))?.0;
        }
        match &next {
            Next::Finish(_) => {
                with_reserve(|| engine::clear_staging(&spec))?;
                // Placed and recorded, the sentinel and S gone, not ready.
                crash_point("ws-restore:staging-cleared");
            }
            other => {
                return Err(not_ours(
                    &self.store,
                    &self.plan.record,
                    &format!("the restore could not be proven ready as it stands ({other:?})"),
                ))
            }
        }
        with_reserve(|| self.check_placed())?;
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

    /// Everything that is made before Git hears of the restore, beside the
    /// staged tree. The tree's `.git` is written by [`engine::publish`] or
    /// [`engine::adopt`], once the id is recorded.
    fn prepared(&self, attach: &Attach) -> Result<(), CheckpointError> {
        // A container that others can use by now gets no registration (B5).
        #[cfg(windows)]
        if let (Some(parent), Some(staging)) = (&self.parent, &self.staging) {
            windows::unchanged(parent, &staging.path, &staging.container)?;
        }
        self.build_private(attach)?;
        admin::exclude_marker(&attach.common_dir)
            .map_err(|why| refusal("ws/restore-git-unfinished", why, JsonObject::new()))?;
        // Nothing is public yet: what appeared at the target meanwhile ends
        // the restore here, with nothing of it left.
        if !self.is_free()? {
            return Err(self.appeared(self.what_appeared()));
        }
        Ok(())
    }

    /// `err` stopped the run before Git knew the workspace: what this run made
    /// is taken away again, and the record goes back to `reclaimed`. Not when an
    /// earlier run made it, nor when a registration is there or cannot be looked
    /// for: then all is kept, for the next run. (Elsewhere than on Windows only
    /// after an error that the next run would meet again.)
    fn undone(&mut self, common: &Path, mut err: CheckpointError) -> CheckpointError {
        let again = matches!(
            err.code,
            "ws/restore-parent-moved"
                | "ws/restore-branch-moved"
                | "ws/restore-target-appeared"
                | crate::staging::CHANGED
        );
        if self.staging.is_none() || !(cfg!(windows) || again) {
            return err;
        }
        let info = Journal::register(self);
        let published = admin::find_own(common, &info.wid, &self.lock()).0;
        if !matches!(published, Answer::Yes(found) if found.is_empty()) {
            return err;
        }
        for kept in [
            " and everything this run made is kept",
            ". Nothing was removed",
        ] {
            err.message = err.message.replace(kept, "");
        }
        if let Err(why) = admin::remove_private(common, Path::new(&info.private)) {
            err.message.push_str(&format!(
                ". {} in the repository could not be removed ({why}); git never reads it",
                info.private
            ));
        }
        self.abandon(err)
    }

    /// Step 1: P, its index from the recorded commit; the main worktree's
    /// `config.worktree` copied when `extensions.worktreeConfig` is on.
    fn build_private(&self, attach: &Attach) -> Result<(), CheckpointError> {
        let info = Journal::register(self);
        use crate::register::gitio::config_bool;
        // Typed boolean (finding 5): `yes`, `1`, `on` are on; unanswered
        // stops.
        let worktree_config = match config_bool(&attach.common_dir, "extensions.worktreeconfig") {
            Answer::Yes(()) => Some(attach.common_dir.join("config.worktree")),
            Answer::No => None,
            Answer::Unknown(why) => return Err(engine::unanswered(Verb::Restore, &why)),
        };
        admin::build_private(&admin::Build {
            common: &attach.common_dir,
            private: Path::new(&info.private),
            target: &self.plan.target,
            head: head_spec(attach),
            commit: &attach.head,
            lock: &self.lock(),
            worktree_config,
            index: None,
        })
        .map_err(|why| {
            refusal(
                "ws/restore-git-unfinished",
                if cfg!(windows) {
                    format!(
                        "building the restore's private registration failed ({why}); nothing was \
                         registered with Git"
                    )
                } else {
                    format!(
                        "building the restore's private registration failed ({why}); nothing was \
                         published. The record stays `restoring`: {} tries again",
                        advice::restore_command(&self.store, &self.plan.record, &["--yes"])
                    )
                },
                JsonObject::new(),
            )
        })
    }
}

/// The marker of the tree at `tree` is the one `op` gives its tree. An older
/// ckpt's record can name the container of another operation.
fn is_staged_by(tree: &Path, workspace_id: &str, op: &RestoreInfo) -> bool {
    let marker = PlatformRootedDir::open(tree).and_then(|dir| read_marker_at(&dir));
    matches!(marker, Ok(Some(m)) if m.workspace_id == workspace_id && m.marker_nonce == op.marker_nonce)
}

/// What is said of a target that cannot be looked at when its restore is let
/// go of.
pub(super) fn unread_target(err: &CheckpointError) -> String {
    format!(
        "{}. If it is, it is kept there as plain files",
        err.message.trim_end_matches('.')
    )
}

/// An empty folder is at `path`, and no mount point.
pub(super) fn is_empty_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
        && std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
        && !checkpoint_fs::mounts::is_mount_point(path).unwrap_or(true)
}

/// `ws restore --abandon` of a restore that was publishing a registration
/// (the same table as `ws new --abandon`, R3.1): before anything may have
/// been public, P goes and a pristine published admin directory is taken
/// back; after, nothing is deleted: the staged tree is placed if its target
/// is free, ckpt's own lock and marker are removed, the rest is described.
/// Staging containers are named, never removed for you. What is left, in
/// words.
pub(super) fn abandon_attached(
    store: &Path,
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
    let mut notes = Vec::new();
    let placed = match is_placed(&target, &record.workspace_id, op) {
        Ok(true) => Target::Ours,
        Ok(false) if crate::staging::gone(&target) => Target::Absent,
        Ok(false) => Target::Other,
        Err(err) if cfg!(windows) => return Err(err),
        Err(err) => {
            notes.push(unread_target(&err));
            Target::Other
        }
    };
    // A container that is no longer ckpt's alone is left whole (B5): nothing
    // in it is placed, and not even ckpt's marker is taken out of it. The
    // caller says so.
    let lost =
        crate::staging::lost(&staging).is_some() || crate::staging::shared(&staging).is_some();
    let mut ev = evidence::gather(&planned, &op.phase, placed);
    if lost {
        // What is in it decides nothing then: the phase says whether a tree
        // can have been moved out of it.
        ev.staging_io = None;
    }
    // Nothing was placed, so an empty folder (the one that the plan saw, say)
    // has no part in the registration, which is taken back as if none was there.
    if cfg!(not(windows))
        && ev.target == Target::Other
        && !ev.may_have_been_public()
        && is_empty_folder(&target)
    {
        ev.target = Target::Absent;
    }
    let plan = resume::abandon(&ev, &planned);
    if let Some(why) = plan.stop {
        return Err(engine::unanswered(Verb::Restore, &why));
    }
    let failed = |why: String| refusal("ws/restore-git-unfinished", why, JsonObject::new());
    if admin::is_gone(&common) {
        notes.push(format!(
            "the repository {} is not there any more: if it was moved, what this restore had \
             begun to register in it was left as it is",
            common.display()
        ));
    }
    let not_put = |why: &CheckpointError| {
        format!(
            "the files were not put at {} ({}): they are kept in {}",
            target.display(),
            why.message,
            staging.join("tree").display()
        )
    };
    let staged_tree = staging.join("tree");
    if plan.place_staged && !lost && !is_staged_by(&staged_tree, &record.workspace_id, op) {
        notes.push(format!(
            "{} does not say that it is this restore's tree, so it was left where it is",
            staged_tree.display()
        ));
    } else if plan.place_staged && !lost {
        if let Err(why) = run::leads_here(&parent) {
            notes.push(not_put(&why));
        } else if let (Ok(dir), Some(sname), Some(tname)) = (
            PlatformRootedDir::open(&parent),
            staging.file_name().and_then(|n| n.to_str()),
            target.file_name().and_then(|n| n.to_str()),
        ) {
            // From the container itself, only while it is ckpt's alone (B5).
            let put = crate::staging::reopen(&dir, &parent, sname)
                .and_then(|container| container.rename_noreplace_into("tree", &dir, tname));
            match put {
                Ok(()) => {
                    let _ = dir.sync_directory("");
                    notes.push(format!(
                        "the placement an earlier run began was finished: the files are at {}",
                        target.display()
                    ));
                }
                // A program that has a file open keeps them there for now.
                Err(err) if cfg!(windows) => return Err(err),
                // A mode that does not let them out: they stay, and are told.
                Err(err) => notes.push(not_put(&err)),
            }
        }
    }
    if let Some(found) = &plan.unpublish {
        if !admin::unpublish(&common, found, Path::new(&info.private), &info.manifest)
            .map_err(failed)?
        {
            // Changed since the decision: kept, and only ckpt's lock goes.
            admin::release_lock(found, &lock).map_err(failed)?;
        }
    }
    for found in &plan.release {
        if let Err(why) = admin::release_lock(found, &lock) {
            return Err(refusal(
                "ws/restore-git-unfinished",
                format!(
                    "ckpt could not remove its own lock from {} ({why}), so the restore is kept \
                     `restoring` (no lock outlives the record that names it): {} removes it, \
                     then {} again",
                    found.display(),
                    advice::code(&admin::release_lock_command(found)),
                    advice::restore_command(store, record, &["--abandon"])
                ),
                JsonObject::new(),
            ));
        }
    }
    admin::remove_private(&common, Path::new(&info.private)).map_err(failed)?;
    run::clear(&staging);
    let staged = (!lost).then(|| staging.join("tree"));
    for tree in std::iter::once(target.clone()).chain(staged) {
        if let Ok(dir) = PlatformRootedDir::open(&tree) {
            if matches!(read_marker_at(&dir), Ok(Some(m)) if m.workspace_id == record.workspace_id && m.marker_nonce == op.marker_nonce)
                && engine::remove_own_marker(&dir, &record.workspace_id, &op.marker_nonce)
            {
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
