//! `ws new` through the atomic registration (crate::register): the steps of
//! a run, its resume, and `--abandon`, both paths. What to do on a resume
//! is decided by [`crate::register::resume`] alone; this carries it out.

use super::*;
use checkpoint_fs::wait_limit::with_reserve;

use crate::register::admin::{self, HeadSpec};
use crate::register::engine::{self, Journal, Seams, Spec};
use crate::register::evidence::{self, Planned, Target};
use crate::register::resume::{self, Next, Stop};
use crate::registry::{RegisterInfo, PHASE_PLACED, PHASE_PLACING};

/// The seams of `ws new` (docs/HAZARDS.md H148: every one is killed in a
/// real process by `ws_new_crash.rs` and the matrix).
pub(super) const SEAMS: Seams = Seams {
    branching: Some("ws-new:branching-recorded"),
    branch_made: Some("ws-new:branch-made"),
    registering: "ws-new:registering-recorded",
    published: "ws-new:published",
    sentinel: "ws-new:sentinel-written",
    placing: "ws-new:placing-recorded",
    renamed: "ws-new:renamed-unrecorded",
    placed: "ws-new:placed-recorded",
};

impl Journal for Run<'_> {
    #[cfg(target_os = "macos")]
    fn check_authorities(&self, placed: bool) -> Result<(), CheckpointError> {
        let auth = self.darwin();
        auth.check_roots(self.registry, &self.plan)?;
        auth.check_staging(
            &self.staging_path(),
            placed.then_some(self.plan.target.as_path()),
        )?;
        let info = self.register_info();
        auth.check_private(
            auth.published
                .as_deref()
                .unwrap_or(Path::new(&info.private)),
            &self.plan.common_dir,
        )
    }

    #[cfg(target_os = "macos")]
    fn check_branch_authority(&self) -> Result<(), CheckpointError> {
        self.darwin().check_branch(&self.plan)
    }

    #[cfg(target_os = "macos")]
    fn fresh_authorities(&self) -> Option<engine::FreshAuthorities<'_>> {
        let auth = self.darwin();
        Some(engine::FreshAuthorities {
            common: &auth.common,
            parent: auth.parent.as_ref()?,
            staging: auth.staging.as_ref()?,
            tree: auth.tree.as_ref()?,
            private: auth.private.as_ref()?,
        })
    }
    #[cfg(windows)]
    fn check_place(&self) -> Result<(), CheckpointError> {
        windows::check_place(self)
    }

    #[cfg(windows)]
    fn not_flushed(&mut self, folder: &Path) -> Result<(), CheckpointError> {
        let what = format!(
            "Windows did not flush the folder {} to the disk (this account may not add files to \
             it), so a power loss soon after can take the workspace out of it again",
            folder.display()
        );
        if self.plan.request.durability == Durability::Durable {
            return Err(fail(
                "ws/new-placed-not-durable",
                format!("the tree was placed, but --sync cannot be kept: {what}"),
            ));
        }
        self.notes.push(what);
        Ok(())
    }

    fn phase(&self) -> String {
        self.create().phase.clone()
    }

    fn register(&self) -> RegisterInfo {
        self.register_info()
    }

    fn record(
        &mut self,
        phase: &str,
        register: Option<RegisterInfo>,
    ) -> Result<(), CheckpointError> {
        let op = self.create().op.clone();
        // The boot the staged tree was written in: a resume that built it
        // again says so with its next phase (until then the record names the
        // earlier boot, which can only make a later resume build it again).
        let boot = self.create().boot_id.clone();
        // The write-ahead rule (each phase's barrier, HAZARDS H148): a phase
        // is durable before the effect outside the store it guards, which a
        // crash could leave half-done for a resume to find: `branching`
        // before `git update-ref` makes the branch, `registering` (with P's
        // manifest and the id) before P is renamed into `worktrees/`, and
        // `placed` before the `placing` sentinel, the other durable proof
        // that the tree may have been public, is removed. `placing` guards
        // nothing the sentinel, written durably just before it, does not
        // already prove (R3.1 reads either), so it is not a barrier: lost,
        // the run falls back to `registering` with the sentinel, and every
        // decision is the same. The record is written under the run's own
        // workspace lock, not the store lock (`update_own_creating`).
        let barrier = phase != PHASE_PLACING;
        let write = || {
            self.registry.update_own_creating(
                &self.store_authority()?,
                &self.record.workspace_id,
                &op,
                barrier,
                |r| {
                    if let Some(c) = r.create.as_mut() {
                        c.phase = phase.to_string();
                        c.boot_id = boot.clone();
                        if let Some(info) = &register {
                            c.register = Some(info.clone());
                        }
                    }
                    Ok(())
                },
            )
        };
        // The tree is in its place: what says so gets the time kept back.
        let (updated, ()) = if phase == PHASE_PLACED {
            with_reserve(write)?
        } else {
            write()?
        };
        self.record = updated;
        Ok(())
    }
}

impl Run<'_> {
    #[cfg(target_os = "macos")]
    pub(super) fn darwin(&self) -> &darwin::Creation {
        self.darwin
            .as_ref()
            .expect("fresh run holds its Darwin authorities")
    }
    pub(super) fn register_info(&self) -> RegisterInfo {
        self.create()
            .register
            .clone()
            .unwrap_or_else(|| RegisterInfo {
                private: admin::private_path(
                    &self.plan.common_dir,
                    &format!(
                        ".ckpt-wsnew-{}-{}",
                        self.record.workspace_id,
                        self.create().op
                    ),
                )
                .to_string_lossy()
                .into_owned(),
                wid: admin::free_id(&self.plan.common_dir, &self.target_name()),
                manifest: Vec::new(),
            })
    }

    pub(super) fn lock(&self) -> String {
        format!("ckpt {}", self.create().marker_nonce)
    }

    pub(super) fn staging_path(&self) -> PathBuf {
        self.parent_path()
            .join(self.staging_name().unwrap_or_default())
    }

    fn head_spec(&self) -> HeadSpec {
        match &self.plan.branch {
            Some(b) => HeadSpec::Branch(b.clone()),
            None => HeadSpec::Detached(self.plan.commit.clone()),
        }
    }

    /// What stands at the target. `Err`, why: it cannot be looked at, or its
    /// marker cannot be read. That is not "nothing", and not "somebody else's".
    fn target_state(&self) -> Result<Target, String> {
        let target = &self.plan.target;
        match std::fs::symlink_metadata(target) {
            Err(err) if staging::is_gone(&err) => return Ok(Target::Absent),
            Err(err) => return Err(err.to_string()),
            Ok(meta) if !meta.is_dir() => return Ok(Target::Other),
            Ok(_) => {}
        }
        let tree = PlatformRootedDir::open(target).map_err(|err| err.message)?;
        let marker = read_marker_at(&tree).map_err(|err| err.message)?;
        let ours = marker.is_some_and(|m| {
            m.workspace_id == self.record.workspace_id
                && m.marker_nonce == self.create().marker_nonce
        });
        Ok(if ours { Target::Ours } else { Target::Other })
    }

    /// What is said of a target that [`Run::target_state`] could not tell.
    fn untold(&self, why: &str) -> String {
        format!(
            "whether {} is the tree this run placed cannot be told ({why})",
            self.plan.target.display()
        )
    }
}

/// The evidence and what it decides, for this run as recorded.
fn judge(run: &Run<'_>) -> Result<(evidence::Evidence, RegisterInfo), CheckpointError> {
    let target = run.target_state().map_err(|why| {
        fail(
            "ws/cannot-tell",
            format!("{}. Nothing was changed", run.untold(&why)),
        )
    })?;
    Ok(judge_with(run, target))
}

/// [`judge`] for `--abandon`, which ends a run whose target cannot be looked at
/// too: what is there is then left like somebody else's, and told (the last).
pub(super) fn judge_to_let_go(run: &Run<'_>) -> (evidence::Evidence, RegisterInfo, Option<String>) {
    let (target, unread) = match run.target_state() {
        Ok(target) => (target, None),
        Err(why) => {
            let told = format!(
                "{}, so it was left as it is, with ckpt's marker {MARKER_FILE} if it has one",
                run.untold(&why)
            );
            (Target::Other, Some(told))
        }
    };
    let (ev, info) = judge_with(run, target);
    (ev, info, unread)
}

fn judge_with(run: &Run<'_>, target: Target) -> (evidence::Evidence, RegisterInfo) {
    let info = run.register_info();
    let staging = run.staging_path();
    let lock = run.lock();
    let planned = Planned {
        common: &run.plan.common_dir,
        target: &run.plan.target,
        staging: &staging,
        lock: &lock,
        commit: &run.plan.commit,
        head: run.head_spec(),
        branch: run.plan.branch.as_deref(),
        new_branch: run.plan.new_branch,
        register: &info,
    };
    let mut ev = evidence::gather(&planned, &run.create().phase, target);
    // H168: a staged tree that was never synced, from another boot, may be
    // torn; the decider builds it again while nothing was public.
    ev.staged_torn = run.create().tree_possibly_torn();
    (ev, info)
}

pub(super) fn planned<'a>(
    run: &'a Run<'_>,
    staging: &'a Path,
    lock: &'a str,
    info: &'a RegisterInfo,
) -> Planned<'a> {
    Planned {
        common: &run.plan.common_dir,
        target: &run.plan.target,
        staging,
        lock,
        commit: &run.plan.commit,
        head: run.head_spec(),
        branch: run.plan.branch.as_deref(),
        new_branch: run.plan.new_branch,
        register: info,
    }
}

/// The refusal of a resume that stops with everything kept.
fn stopped(run: &Run<'_>, stop: Stop) -> CheckpointError {
    #[cfg(target_os = "macos")]
    {
        let reason = match stop {
            Stop::Unanswered(why) => why,
            Stop::BranchLocked(path) => {
                format!("Git branch lock at {} is in the way", path.display())
            }
            Stop::BranchInUse(path) => {
                format!("the Git branch is checked out at {}", path.display())
            }
            Stop::PlacingBlocked => format!("{} is occupied", run.plan.target.display()),
        };
        fail(
            "ws/new-interrupted",
            format!("{reason}. {}", INTERRUPTED_ON_MACOS),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let way = |flag| crate::reclaim::new_command(run.registry.store(), &run.record.name, flag);
        let (go_on, let_go) = (way("--continue"), way("--abandon"));
        match stop {
            Stop::Unanswered(why) => engine::unanswered(engine::Verb::New, &why),
            Stop::BranchLocked(lock) => fail(
                "ws/new-branch-locked",
                format!(
                    "a git lock on the branch this run was creating is in the way ({}): a `git \
                 update-ref` that stopped part way leaves one, and so does a git working there \
                 now, and nothing proves whose it is (H166). Nothing was changed; once it is \
                 gone, {go_on} goes on; {let_go} \
                 lets go of this run",
                    lock.display()
                ),
            ),
            Stop::BranchInUse(other) => fail(
                "ws/new-branch-in-use",
                format!(
                    "branch {} is checked out in another worktree ({}); git keeps a branch to one \
                 worktree. Nothing was changed: {let_go} lets go of this \
                 run and keeps the branch",
                    run.plan.branch.as_deref().unwrap_or(""),
                    other.display()
                ),
            ),
            Stop::PlacingBlocked => fail(
                "ws/new-placing-blocked",
                format!(
                    "this workspace's tree was being placed and is still in {}, and {} is taken; \
                 nothing was touched. Move one of them, then run the command again",
                    run.staging_path().join("tree").display(),
                    run.plan.target.display()
                ),
            ),
        }
    }
}

/// The refusal of a resume that is not this run's to finish.
fn not_ours(run: &Run<'_>, why: &str) -> CheckpointError {
    #[cfg(target_os = "macos")]
    return fail(
        "ws/new-not-ours",
        format!(
            "workspace {}: {why}. {}",
            run.record.name, INTERRUPTED_ON_MACOS
        ),
    );
    #[cfg(not(target_os = "macos"))]
    fail(
        "ws/new-not-ours",
        format!(
            "{why}; nothing was touched, and `--continue` cannot finish it: {} lets go of this \
             run and keeps what is there as it is",
            crate::reclaim::new_command(run.registry.store(), &run.record.name, "--abandon")
        ),
    )
}

/// Take back everything private and a pristine published admin directory,
/// before anything may have been public (R2.1, R3.1); a branch this run
/// made is kept for the rebuild to take up.
fn restart(
    run: &mut Run<'_>,
    ev: &evidence::Evidence,
    info: &RegisterInfo,
) -> Result<(), CheckpointError> {
    if let Some(found) = ev.admin() {
        let taken = admin::unpublish(
            &run.plan.common_dir,
            found,
            Path::new(&info.private),
            &info.manifest,
        )
        .map_err(|why| fail("ws/new-register-failed", why))?;
        if !taken {
            return Err(not_ours(
                run,
                &format!(
                    "the worktree registration {} this run published has been used or changed \
                     since (H165)",
                    found.display()
                ),
            ));
        }
    }
    admin::remove_private(&run.plan.common_dir, Path::new(&info.private))
        .map_err(|why| fail("ws/new-register-failed", why))?;
    if run.remove_staging()? {
        run.notes
            .push("removed the staging the interrupted run left, to build it again".to_string());
    }
    Ok(())
}

/// Step 1 (design section 3, R2.5): P, with the invoking worktree's
/// `config.worktree` when `extensions.worktreeConfig` is on, and `index`
/// (the fast path's prepared index) as `P/index`; without one, `git
/// read-tree` of the commit fills it (the slow path's checkout then
/// rewrites it).
fn build_private(run: &mut Run<'_>, index: Option<&[u8]>) -> Result<(), CheckpointError> {
    let info = run.register_info();
    use crate::register::gitio::{config_bool, Answer};
    // Typed boolean (finding 5): `yes`, `1`, `on` are on; unanswered stops.
    let worktree_config = match config_bool(&run.plan.common_dir, "extensions.worktreeconfig") {
        Answer::Yes(()) => {
            // The invoking worktree's own git directory; not finding it is
            // unanswered, never "no config.worktree".
            let out = crate::git::run(
                &run.plan.request.project_root,
                &["rev-parse", "--absolute-git-dir"],
            )
            .map_err(|e| engine::unanswered(engine::Verb::New, &e.reason()))?;
            let dir = git_text(out);
            if dir.is_empty() {
                return Err(engine::unanswered(
                    engine::Verb::New,
                    "git named no git directory for the project",
                ));
            }
            Some(PathBuf::from(dir).join("config.worktree"))
        }
        Answer::No => None,
        Answer::Unknown(why) => return Err(engine::unanswered(engine::Verb::New, &why)),
    };
    #[cfg(target_os = "macos")]
    {
        run.check_authorities(false)?;
        let private = run
            .darwin()
            .make_private(Path::new(&info.private), &run.plan.common_dir)?;
        run.darwin
            .as_mut()
            .expect("fresh run holds its Darwin authorities")
            .private = Some(private);
        run.check_authorities(false)?;
        checkpoint_format::seam::pause_point("ws-new:darwin-private-made");
    }
    let build = admin::Build {
        common: &run.plan.common_dir,
        private: Path::new(&info.private),
        target: &run.plan.target,
        head: run.head_spec(),
        commit: &run.plan.commit,
        lock: &run.lock(),
        worktree_config,
        index,
    };
    #[cfg(not(target_os = "macos"))]
    let built = admin::build_private(&build);
    #[cfg(target_os = "macos")]
    let built = {
        let private = run
            .darwin()
            .private
            .as_ref()
            .expect("the registration was made");
        // Every write in P goes through the held P; no git command runs
        // in P until the checkout, which checks P again first.
        run.check_authorities(false)?;
        let built = admin::build_private_on_apfs(&build, private);
        run.check_authorities(false)?;
        built
    };
    built.map_err(|why| {
        fail(
            "ws/new-register-failed",
            format!(
                "building this run's private registration failed ({why}); nothing was published"
            ),
        )
    })?;
    #[cfg(target_os = "macos")]
    run.darwin()
        .private
        .as_ref()
        .expect("the registration was built")
        .sync_directory("")?;
    Ok(())
}

/// Step 2's end, both paths: the marker excluded from git, then the marker,
/// durably (all while the tree is private). The only write of the marker
/// into a new tree (H159). The tree's `.git` gitfile is written by step 5
/// ([`engine::publish`], or [`engine::adopt`] on a resume), after the
/// worktree id is recorded and before the registration is published: every
/// way to the placement passes through one of them, so writing it here as
/// well only cost a second durable write.
fn prepare_tree(run: &Run<'_>) -> Result<(), CheckpointError> {
    #[cfg(not(target_os = "macos"))]
    let tree = run.staging_path().join("tree");
    #[cfg(not(target_os = "macos"))]
    let failed = |why: String| fail("ws/new-register-failed", why);
    #[cfg(not(target_os = "macos"))]
    admin::exclude_marker(&run.plan.common_dir).map_err(failed)?;
    #[cfg(target_os = "macos")]
    run.darwin().exclude_marker(&run.plan.common_dir)?;
    let marker = run
        .registry
        .marker_bytes(&run.record.workspace_id, &run.create().marker_nonce)?;
    #[cfg(not(target_os = "macos"))]
    PlatformRootedDir::open(&tree)?.durable_write(
        MARKER_FILE,
        &marker,
        checkpoint_fs::PublishOptions::DURABLE,
    )?;
    #[cfg(target_os = "macos")]
    {
        let tree = run
            .darwin()
            .tree
            .as_ref()
            .expect("fresh checkout built its tree");
        tree.create_file_exclusive_durable(MARKER_FILE, &marker)?
            .ok_or_else(|| {
                fail(
                    "ws/new-register-failed",
                    "the workspace marker name is already occupied",
                )
            })?;
    }
    Ok(())
}

/// Ask the decider ([`resume::next`]) about the run as it is now; its
/// stops and not-ours answers are refusals.
fn decide(run: &Run<'_>) -> Result<(Next, evidence::Evidence, RegisterInfo), CheckpointError> {
    #[cfg(not(windows))]
    let (ev, info) = judge(run)?;
    #[cfg(windows)]
    let (ev, info) = {
        let (mut ev, info) = judge(run)?;
        windows::without_what_changed(run, &mut ev)?;
        (ev, info)
    };
    Ok((decide_on(run, &ev)?, ev, info))
}

/// [`decide`], of this evidence.
pub(super) fn decide_on(run: &Run<'_>, ev: &evidence::Evidence) -> Result<Next, CheckpointError> {
    let info = run.register_info();
    match resume::next(ev, &planned(run, &run.staging_path(), &run.lock(), &info)) {
        Next::Stop(stop) => Err(stopped(run, stop)),
        Next::NotOurs(why) => Err(not_ours(run, &why)),
        next => Ok(next),
    }
}

/// The run, fresh or resumed, both paths.
pub(super) fn run_new(
    run: &mut Run<'_>,
    resumed: bool,
    source: Option<Source>,
) -> Result<NewReport, CheckpointError> {
    let fast = run.plan.method == Method::Fast;
    let mut built: Option<FastBuilt> = None;
    // What `--sync` promises of the tree is said only when the record says it
    // of the tree that an earlier run built, or this run did it.
    let durable = run.plan.request.durability == Durability::Durable;
    let mut tree_synced = run.create().tree_synced == Some(true);
    let mut next = if resumed {
        let (next, ev, info) = decide(run)?;
        #[cfg(windows)]
        let (next, ev) = {
            let mut ev = ev;
            (windows::go_on(run, next, &mut ev)?, ev)
        };
        if next == Next::Restart {
            restart(run, &ev, &info)?;
        } else {
            // What was put in the tree meanwhile goes with it.
            #[cfg(windows)]
            if durable && !ev.may_have_been_public() {
                windows::sync_tree(run)?;
                tree_synced = true;
            }
        }
        next
    } else {
        Next::Restart
    };
    let t = Instant::now();
    let staging = run.staging_path();
    let lock = run.lock();
    let commit = run.plan.commit.clone();
    if next == Next::Restart {
        // Steps 1 and 2, all private.
        if fast {
            let done = build_fast(run, resumed, source)?;
            build_private(run, Some(&done.index))?;
            built = Some(done);
        } else {
            build_private(run, None)?;
            build_slow(run)?;
            tree_synced = durable;
        }
        prepare_tree(run)?;
        if resumed {
            // Built in this boot: the next phase record says so (H168).
            if let Some(c) = run.record.create.as_mut() {
                c.boot_id = crate::registry::current_boot_id();
            }
        }
        crash_point("ws-new:staged-private");
        #[cfg(windows)]
        checkpoint_format::seam::pause_point("ws-new:staged-before-publication");
        #[cfg(target_os = "macos")]
        {
            checkpoint_format::seam::pause_point("ws-new:darwin-staged-before-publication");
            run.check_authorities(false)?;
            // Taken after intent: the run's record stays, so this is never
            // the slot race a new plan may retry (`ws/new-target-exists`).
            if !staging::gone(&run.plan.target) {
                return Err(fail(
                    "ws/new-placing-blocked",
                    format!(
                        "{} became occupied. The staged tree is still at {}. {}",
                        run.plan.target.display(),
                        staging.join("tree").display(),
                        INTERRUPTED_ON_MACOS
                    ),
                ));
            }
        }
        next = Next::Branch;
    }
    let head = run.head_spec();
    let new_branch = run.plan.branch.clone().filter(|_| run.plan.new_branch);
    let spec = Spec {
        verb: engine::Verb::New,
        common: &run.plan.common_dir.clone(),
        target: &run.plan.target.clone(),
        staging: &staging,
        commit: &commit,
        head,
        new_branch: new_branch.as_deref(),
        seams: &SEAMS,
    };
    if next == Next::Branch {
        let ours = run.create().phase != CREATE_INTENT;
        engine::make_branch(&spec, run, ours)?;
        next = Next::Publish;
    }
    // Publication, adoption and placement never lead to ready by
    // themselves: once the tree is placed the decider is asked again, and
    // only its `Finish` (every proof: the two-way link, the planned HEAD,
    // ref and readable commit, the branch free) goes on.
    let placing = match &next {
        Next::Publish => {
            let _published = engine::publish(&spec, run)?;
            #[cfg(target_os = "macos")]
            {
                run.darwin
                    .as_mut()
                    .expect("fresh run holds its Darwin authorities")
                    .published = Some(_published);
            }
            true
        }
        Next::Adopt(admin_dir) => {
            engine::adopt(&spec, run, admin_dir)?;
            true
        }
        Next::Place(_) => true,
        _ => false,
    };
    if placing {
        engine::place(&spec, run)?;
        // The tree is in its place: what is left of the run gets the time kept
        // back, so that it does not stop short of ready for another program.
        next = with_reserve(|| decide(run))?.0;
    }
    match &next {
        Next::Finish(_) => {
            #[cfg(not(target_os = "macos"))]
            with_reserve(|| engine::clear_staging(&spec))?;
            #[cfg(windows)]
            windows::tell_what_is_left(run, &staging);
            // Placed and recorded, the sentinel and S gone, not yet ready.
            crash_point("ws-new:staging-cleared");
        }
        other => {
            return Err(not_ours(
                run,
                &format!("the run could not be proven ready as it stands ({other:?})"),
            ))
        }
    }
    run.timings.push(("git", t.elapsed().as_millis() as u64));
    // Steps 9 and 10: ready, then the lock, last.
    let t = Instant::now();
    let checkpoint = run.create().checkpoint.clone();
    #[cfg(windows)]
    if durable {
        with_reserve(|| windows::settle(run))?;
    }
    let record = with_reserve(|| ready(run, if fast { checkpoint.clone() } else { None }))?;
    // Ready is ready: the lock goes whatever this answers, and then it is told.
    #[cfg(windows)]
    let recorded = match durable {
        true => with_reserve(|| windows::record_flushed(run)),
        false => Ok(()),
    };
    run.timings.push(("record", t.elapsed().as_millis() as u64));
    crash_point("ws-new:ready-lock-unremoved");
    #[cfg(not(target_os = "macos"))]
    let left =
        with_reserve(|| engine::unlock(&run.plan.common_dir, &run.register_info().wid, &lock));
    #[cfg(target_os = "macos")]
    let left = match run.darwin().unlock(&lock, &run.plan.common_dir) {
        Ok(()) => Vec::new(),
        Err(err) => vec![format!(
            "the workspace is ready. ckpt could not remove its Git lock ({})",
            err.message
        )],
    };
    run.notes.extend(left);
    #[cfg(windows)]
    if durable {
        recorded.and_then(|()| with_reserve(|| windows::unlock_flushed(run)))?;
    }
    let synced = built.as_ref().map_or(tree_synced, |b| b.synced);
    if durable && !synced {
        run.notes.push(
            "the record of this run, from an older ckpt, does not say whether its tree was \
             flushed, so ckpt cannot say that it is on the disk, though --sync was given"
                .to_string(),
        );
    }
    let method = run.plan.method.clone();
    Ok(NewReport {
        record,
        method,
        commit: run.plan.commit.clone(),
        branch: run.plan.branch.clone(),
        checkpoint: if fast { checkpoint } else { None },
        imported: built.as_ref().is_some_and(|b| b.imported),
        files: built.as_ref().map_or(0, |b| b.files),
        links: built.as_ref().map_or(0, |b| b.links),
        bytes: built.as_ref().map_or(0, |b| b.bytes),
        synced,
        resumed,
        index_prepared: built.is_some(),
        git: GitOutcome {
            kind: "attached",
            detail: format!(
                "registered with {} {}",
                run.plan.common_dir.display(),
                match &run.plan.branch {
                    Some(b) => format!("on branch {b} at {}", short(&run.plan.commit)),
                    None => format!("detached at {}", short(&run.plan.commit)),
                }
            ),
            commands: Vec::new(),
        },
        timings: run.timings.clone(),
        notes: run.notes.clone(),
        #[cfg(windows)]
        access: Some(windows::access(&run.plan.target)),
    })
}

/// Remove ckpt's marker from `tree` only if it is still the one this run
/// wrote: judged on the open handle of the very entry the unlink acts on
/// (anything else, swapped in meanwhile, is put back untouched).
pub(super) fn remove_own_marker(run: &Run<'_>, tree: &PlatformRootedDir) -> bool {
    engine::remove_own_marker(tree, &run.record.workspace_id, &run.create().marker_nonce)
}

/// What to do with a tree ws new let go of. No checkpoint holds what was
/// changed or added in it, so removing it is said to be for good.
#[cfg(not(windows))]
pub(super) const UNSAVED_TREE: &str =
    "No checkpoint holds it as it is now (anything changed or added in \
     it is nowhere else), so removing it cannot be undone: copy out what you want, or `ckpt ws \
     adopt` it and `ckpt ws save` it, before you remove it. Or keep it.";

/// `--abandon` (design section 4, R3.1): before anything may have been
/// public, everything private and a pristine published admin directory go;
/// after, nothing is deleted: the staged tree is placed if the target is
/// free, ckpt's own lock and marker are removed, the rest is described.
/// A branch this run made is kept and named. The record goes last. (Windows:
/// [`windows::abandon_run`].)
#[cfg(not(windows))]
pub(super) fn abandon_run(run: &Run<'_>) -> Result<Vec<String>, CheckpointError> {
    let (mut ev, info, unread) = judge_to_let_go(run);
    let staging = run.staging_path();
    // A container that is not ckpt's to use any more, or cannot be read, stays
    // as it is, and does not keep the run from ending.
    let lost = staging::lost(&staging);
    if lost.is_some() {
        ev.leave_staging();
    }
    let lock = run.lock();
    let p = planned(run, &staging, &lock, &info);
    let plan = resume::abandon(&ev, &p);
    if let Some(why) = plan.stop {
        return Err(engine::unanswered(engine::Verb::New, &why));
    }
    let mut notes: Vec<String> = lost.iter().cloned().collect();
    let failed = |why: String| fail("ws/new-register-failed", why);
    if plan.place_staged && lost.is_none() {
        let parent = PlatformRootedDir::open(&run.parent_path())?;
        let sname = run.staging_name().unwrap_or_default();
        parent.rename_noreplace(&format!("{sname}/tree"), &run.target_name())?;
        let _ = parent.sync_directory("");
        notes.push(format!(
            "the placement an earlier run began was finished: the tree is at {}",
            run.plan.target.display()
        ));
    }
    if let Some(found) = &plan.unpublish {
        if !admin::unpublish(
            &run.plan.common_dir,
            found,
            Path::new(&info.private),
            &info.manifest,
        )
        .map_err(failed)?
        {
            // Changed since the decision: kept, and only ckpt's lock goes.
            admin::release_lock(found, &lock).map_err(failed)?;
        }
    }
    let mut left = Vec::new();
    for found in &plan.release {
        if let Err(why) = admin::release_lock(found, &lock) {
            left.push(format!(
                "ckpt could not remove its own lock from {} ({why}): {} removes it",
                found.display(),
                checkpoint_reconcile::restore_command::fenced(&admin::release_lock_command(found))
            ));
        }
    }
    if !left.is_empty() {
        // No lock outlives the record that names it (review round 9).
        return Err(fail(
            "ws/new-git-failed",
            format!(
                "{}; the run is kept `creating`: remove the lock, then `ckpt ws new {} \
                 --abandon` again. Nothing was removed",
                left.join("; "),
                run.record.name
            ),
        ));
    }
    if plan.remove_private {
        admin::remove_private(&run.plan.common_dir, Path::new(&info.private)).map_err(failed)?;
    }
    let removed = plan.remove_staging && lost.is_none() && run.remove_staging()?;
    if ev.may_have_been_public() {
        // A tree kept in S may have been public: S keeps that in itself
        // before the record that says so is dropped (finding 3).
        engine::keep_public_mark(&staging)?;
    }
    if !plan.remove_staging && lost.is_none() {
        let spec_parent = run.parent_path();
        if let Ok(parent) = PlatformRootedDir::open(&spec_parent) {
            let sname = run.staging_name().unwrap_or_default();
            if matches!(parent.metadata(&format!("{sname}/tree")), Ok(None)) {
                let _ = parent.remove_entry(&format!("{sname}/{}", evidence::SENTINEL));
                let _ = staging::remove_emptied(&parent, &sname);
            }
        }
    }
    // ckpt's own marker, wherever the tree is now.
    let mut where_kept = None;
    let staged = lost.is_none().then(|| staging.join("tree"));
    for tree in std::iter::once(run.plan.target.clone()).chain(staged) {
        if let Ok(dir) = PlatformRootedDir::open(&tree) {
            if matches!(read_marker_at(&dir), Ok(Some(m)) if m.workspace_id == run.record.workspace_id)
            {
                remove_own_marker(run, &dir);
                where_kept.get_or_insert(tree);
            }
        }
    }
    if let Some(tree) = where_kept {
        notes.push(format!(
            "{} holds the files of {}; nothing in it was removed but ckpt's own marker, and it \
             is not a registered workspace. {UNSAVED_TREE}",
            tree.display(),
            run.plan.rev
        ));
    } else if unread.is_none() && !staging::gone(&run.plan.target) {
        notes.push(format!(
            "{} is kept as it is (it holds no marker of this run); nothing in it was touched. \
             {UNSAVED_TREE}",
            run.plan.target.display()
        ));
    }
    notes.extend(unread);
    notes.extend(plan.describe);
    notes.extend(plan.branch);
    if removed {
        notes.push("removed the staging directory the interrupted run left".to_string());
    }
    let op = run.create().op.clone();
    run.registry.discard_create(&run.record.workspace_id, &op)?;
    Ok(notes)
}
