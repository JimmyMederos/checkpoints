//! Steps 3 to 8 and 10 of the protocol (design section 3, R2.4, R2.7),
//! shared by `ws new` and `ws restore`: the branch, the publication of the
//! private admin directory, the placement of the tree, and the last unlock.
//! Each durable record write comes before the step it names.

use std::path::{Path, PathBuf};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_fs::{PlatformRootedDir, PublishOptions};
use checkpoint_store::seam::{crash_point, pause_point};

use super::admin::{self, HeadSpec};
use super::evidence::SENTINEL;
use super::gitio::{self, Answer};
use crate::registry::{
    RegisterInfo, PHASE_BRANCHING, PHASE_PLACED, PHASE_PLACING, PHASE_REGISTERING,
};
use crate::staging;

/// Where the operation records its progress (the `creating` or
/// `restoring` record), durably, before each step.
pub(crate) trait Journal {
    fn phase(&self) -> String;
    fn register(&self) -> RegisterInfo;
    #[cfg(target_os = "macos")]
    fn check_authorities(&self, _placed: bool) -> Result<(), CheckpointError> {
        Ok(())
    }
    #[cfg(target_os = "macos")]
    fn check_branch_authority(&self) -> Result<(), CheckpointError> {
        Ok(())
    }
    #[cfg(target_os = "macos")]
    fn fresh_authorities(&self) -> Option<FreshAuthorities<'_>> {
        None
    }
    /// The folder the tree goes into is still the one the operation began in.
    /// Asked right before Git hears of the place and right before the tree is
    /// renamed to it.
    fn check_place(&self) -> Result<(), CheckpointError> {
        Ok(())
    }
    /// The container, held open, that the tree is renamed out of next.
    fn check_container(&self, _container: &PlatformRootedDir) -> Result<(), CheckpointError> {
        Ok(())
    }
    /// The tree is in its place, but the folder at the path given could not be
    /// flushed to the disk (Windows: no right to add files to it). Told, or an
    /// error where the operation promised to be durable.
    fn not_flushed(&mut self, _folder: &Path) -> Result<(), CheckpointError> {
        Ok(())
    }
    /// The plan of this run saw an empty folder at the target and said that
    /// the tree takes its place.
    fn replaces_an_empty_folder(&self) -> bool {
        false
    }
    /// Record `phase` (and `register`, when given) in one durable write.
    fn record(
        &mut self,
        phase: &str,
        register: Option<RegisterInfo>,
    ) -> Result<(), CheckpointError>;
}

/// The directories held since this operation's APFS preflight and checkout.
#[cfg(target_os = "macos")]
pub(crate) struct FreshAuthorities<'a> {
    pub common: &'a PlatformRootedDir,
    pub parent: &'a PlatformRootedDir,
    pub staging: &'a PlatformRootedDir,
    pub tree: &'a PlatformRootedDir,
    pub private: &'a PlatformRootedDir,
}

/// The crash seams of one verb, step by step.
pub(crate) struct Seams {
    /// `ws restore` makes no branch: none.
    pub branching: Option<&'static str>,
    pub branch_made: Option<&'static str>,
    pub registering: &'static str,
    pub published: &'static str,
    pub sentinel: &'static str,
    pub placing: &'static str,
    pub renamed: &'static str,
    pub placed: &'static str,
}

/// What the steps act on.
pub(crate) struct Spec<'a> {
    pub verb: Verb,
    pub common: &'a Path,
    pub target: &'a Path,
    /// S, the staging container (its `tree` is what is placed).
    pub staging: &'a Path,
    pub commit: &'a str,
    pub head: HeadSpec,
    /// A branch this operation creates.
    pub new_branch: Option<&'a str>,
    pub seams: &'a Seams,
}

/// Which verb runs the steps: the refusal codes are its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    New,
    Restore,
}

impl Verb {
    /// `<verb>-<what>` as a static code.
    pub(crate) fn code(self, what: &str) -> &'static str {
        match (self, what) {
            (Verb::New, "git-unanswered") => "ws/new-git-unanswered",
            (Verb::New, "branch-exists") => "ws/new-branch-exists",
            (Verb::New, "git-failed") => "ws/new-git-failed",
            (Verb::New, "register-failed") => "ws/new-register-failed",
            (Verb::New, "branch-in-use") => "ws/new-branch-in-use",
            (Verb::New, "branch-moved") => "ws/new-branch-moved",
            (Verb::New, "placing-blocked") => "ws/new-placing-blocked",
            (Verb::New, "place-failed") => "ws/new-place-failed",
            (Verb::New, "placed-not-durable") => "ws/new-placed-not-durable",
            (Verb::Restore, "git-unanswered") => "ws/restore-git-unanswered",
            (Verb::Restore, "branch-in-use") => "ws/restore-branch-in-use",
            (Verb::Restore, "branch-moved") => "ws/restore-branch-moved",
            (Verb::Restore, "placing-blocked") => "ws/restore-placing-blocked",
            (Verb::Restore, "place-failed") => "ws/restore-place-failed",
            (Verb::Restore, "placed-not-durable") => "ws/restore-placed-not-durable",
            (Verb::Restore, _) => "ws/restore-git-unfinished",
            (Verb::New, _) => "ws/new-git-failed",
        }
    }
}

fn fail(code: &'static str, message: String) -> CheckpointError {
    refusal(code, message, JsonObject::new())
}

/// The text every stop of an unanswered git says.
pub(crate) fn unanswered(verb: Verb, why: &str) -> CheckpointError {
    if cfg!(target_os = "macos") && verb == Verb::New {
        return fail(
            verb.code("git-unanswered"),
            format!("Git did not answer ({why})"),
        );
    }
    fail(
        verb.code("git-unanswered"),
        format!(
            "git did not answer ({why}); nothing was changed and everything this run made is \
             kept. Check the repository, then run the command again"
        ),
    )
}

/// Step 3: phase `branching`, then `git update-ref refs/heads/<b> <commit>
/// ""` (create-only: it fails if the branch exists). `ours`: the record
/// already says this run made it (a resume), so a branch at the planned
/// commit is taken up.
pub(crate) fn make_branch(
    spec: &Spec<'_>,
    journal: &mut dyn Journal,
    ours: bool,
) -> Result<(), CheckpointError> {
    let Some(branch) = spec.new_branch else {
        return Ok(());
    };
    match gitio::branch_tip(spec.common, branch) {
        Answer::Yes(tip) if ours && tip == spec.commit => return Ok(()),
        Answer::Yes(tip) => {
            return Err(fail(
                spec.verb.code("branch-exists"),
                format!(
                    "branch {branch} exists (at {}) and this run did not make it; nothing was \
                     changed",
                    tip.get(..12).unwrap_or(&tip)
                ),
            ))
        }
        Answer::Unknown(why) => return Err(unanswered(spec.verb, &why)),
        Answer::No => {}
    }
    journal.record(PHASE_BRANCHING, None)?;
    if let Some(seam) = spec.seams.branching {
        crash_point(seam);
    }
    #[cfg(target_os = "macos")]
    {
        journal.check_authorities(false)?;
        journal.check_branch_authority()?;
    }
    let full = format!("refs/heads/{branch}");
    #[cfg(target_os = "macos")]
    let args = ["update-ref", "--no-deref", &full, spec.commit, ""];
    #[cfg(not(target_os = "macos"))]
    let args = ["update-ref", &full, spec.commit, ""];
    if let Err(why) = gitio::write(spec.common, &[], None, &args) {
        // What git said is reported; the record stays (a resume looks at
        // the branch again: made, absent, or held by a ref lock, H166).
        let advice = if cfg!(target_os = "macos") {
            "workspace recovery is unavailable on macOS. Keep the artifacts and use another workspace name"
        } else if cfg!(windows) {
            "what Git said is usually gone when the command runs again"
        } else {
            "run the command again with `--continue`, or `--abandon`"
        };
        return Err(fail(
            spec.verb.code("git-failed"),
            format!("creating branch {branch} failed ({why}); everything this run made is kept: {advice}"),
        ));
    }
    if let Some(seam) = spec.seams.branch_made {
        crash_point(seam);
    }
    Ok(())
}

/// Steps 4 and 5 (R2.4, R3.2): the branch checked out nowhere else; the
/// final manifest of P and the worktree id recorded durably with phase
/// `registering`; the private gitfile made to name that id; P renamed,
/// no-replace, to `worktrees/<wid>`, with the next free id on a collision.
pub(crate) fn publish(
    spec: &Spec<'_>,
    journal: &mut dyn Journal,
) -> Result<PathBuf, CheckpointError> {
    #[cfg(target_os = "macos")]
    journal.check_authorities(false)?;
    #[cfg(windows)]
    drop(private_tree(spec)?);
    let branch = match &spec.head {
        HeadSpec::Branch(b) => Some(b.as_str()),
        HeadSpec::Detached(_) => None,
    };
    if let Some(branch) = branch {
        match admin::branch_in_use(spec.common, branch, None) {
            Answer::Yes(Some(other)) => return Err(in_use(spec.verb, branch, &other)),
            Answer::Unknown(why) => return Err(unanswered(spec.verb, &why)),
            _ => {}
        }
        // The index that was built is of this commit: a branch that moved
        // since would show what it gained as edits.
        if spec.new_branch.is_none() {
            let now = match gitio::branch_tip(spec.common, branch) {
                Answer::Yes(tip) if tip == spec.commit => None,
                Answer::Yes(tip) => Some(format!("is at {} now", tip.get(..12).unwrap_or(&tip))),
                Answer::No => Some("is gone".to_string()),
                Answer::Unknown(why) => return Err(unanswered(spec.verb, &why)),
            };
            if let Some(now) = now {
                return Err(fail(
                    spec.verb.code("branch-moved"),
                    format!(
                        "branch {branch} {now}, not at {}, where it was when this run began; \
                         nothing was registered with Git",
                        spec.commit.get(..12).unwrap_or(spec.commit)
                    ),
                ));
            }
        }
    }
    let mut info = journal.register();
    let private = PathBuf::from(&info.private);
    #[cfg(not(target_os = "macos"))]
    let manifest = admin::manifest(&private);
    #[cfg(target_os = "macos")]
    let manifest = match journal.fresh_authorities() {
        Some(auth) => admin::manifest_on_apfs(auth.private),
        None => admin::manifest(&private),
    };
    info.manifest = manifest.map_err(|why| fail(spec.verb.code("register-failed"), why))?;
    #[cfg(not(windows))]
    let tree = spec.staging.join("tree");
    loop {
        journal.record(PHASE_REGISTERING, Some(info.clone()))?;
        #[cfg(target_os = "macos")]
        journal.check_authorities(false)?;
        #[cfg(not(any(target_os = "macos", windows)))]
        let gitfile = admin::write_gitfile(&tree, spec.common, &info.wid);
        #[cfg(windows)]
        let gitfile = admin::write_gitfile_in(&private_tree(spec)?, spec.common, &info.wid);
        #[cfg(target_os = "macos")]
        let gitfile = match journal.fresh_authorities() {
            Some(auth) => admin::write_gitfile_in(auth.tree, spec.common, &info.wid),
            None => admin::write_gitfile(&tree, spec.common, &info.wid),
        };
        gitfile.map_err(|why| fail(spec.verb.code("register-failed"), why))?;
        crash_point(spec.seams.registering);
        journal.check_place()?;
        #[cfg(target_os = "macos")]
        journal.check_authorities(false)?;
        let by_path = || {
            admin::publish(spec.common, &private, &info.wid)
                .map_err(|why| fail(spec.verb.code("register-failed"), why))
        };
        #[cfg(not(target_os = "macos"))]
        let published = by_path()?;
        #[cfg(target_os = "macos")]
        let published = match journal.fresh_authorities() {
            Some(auth) => admin::publish_on_apfs(auth.common, auth.private, &private, &info.wid)?,
            None => by_path()?,
        };
        if published {
            break;
        }
        info.wid = admin::free_id(spec.common, &info.wid);
    }
    crash_point(spec.seams.published);
    Ok(spec.common.join("worktrees").join(&info.wid))
}

/// The tree that is about to be written in, held open: it and its container
/// are as private as ckpt made them (B5). `place` asks again.
#[cfg(windows)]
fn private_tree(spec: &Spec<'_>) -> Result<PlatformRootedDir, CheckpointError> {
    let parent_path = spec.target.parent().unwrap_or(spec.target);
    let name = spec.staging.file_name().unwrap_or_default();
    let parent = PlatformRootedDir::open(parent_path)?;
    let container = staging::reopen(&parent, parent_path, &name.to_string_lossy())?;
    staging::private_tree(&container, spec.staging, "tree")?.ok_or_else(|| {
        fail(
            spec.verb.code("register-failed"),
            format!("{} is gone", spec.staging.join("tree").display()),
        )
    })
}

/// The refusal when another worktree has the branch checked out (R2.3).
pub(crate) fn in_use(verb: Verb, branch: &str, other: &Path) -> CheckpointError {
    fail(
        verb.code("branch-in-use"),
        format!(
            "branch {branch} is checked out in another worktree ({}); git keeps a branch to one \
             worktree, so this run does not publish its own. Nothing was removed",
            other.display()
        ),
    )
}

/// R2.4.3, before placement only: the record and the private gitfile take
/// the id of the admin directory found by its lock.
pub(crate) fn adopt(
    spec: &Spec<'_>,
    journal: &mut dyn Journal,
    admin_dir: &Path,
) -> Result<(), CheckpointError> {
    #[cfg(windows)]
    let tree = private_tree(spec)?;
    let wid = admin_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut info = journal.register();
    if info.wid != wid {
        info.wid = wid.clone();
        let phase = journal.phase();
        journal.record(&phase, Some(info))?;
    }
    #[cfg(windows)]
    let written = admin::write_gitfile_in(&tree, spec.common, &wid);
    #[cfg(not(windows))]
    let written = admin::write_gitfile(&spec.staging.join("tree"), spec.common, &wid);
    written.map_err(|why| fail(spec.verb.code("register-failed"), why))
}

/// Steps 6 to 8 (R2.7): the sentinel, durably; phase `placing`; the tree
/// renamed, no-replace, to the target and the parent synced; phase
/// `placed`; the sentinel and S removed. Nothing in the tree is rewritten.
pub(crate) fn place(spec: &Spec<'_>, journal: &mut dyn Journal) -> Result<(), CheckpointError> {
    journal.check_place()?;
    #[cfg(target_os = "macos")]
    journal.check_authorities(false)?;
    let parent_path = spec.target.parent().unwrap_or(spec.target);
    #[cfg(not(target_os = "macos"))]
    let parent = PlatformRootedDir::open(parent_path)?;
    #[cfg(target_os = "macos")]
    let parent = match journal.fresh_authorities() {
        Some(auth) => auth.parent.try_clone()?,
        None => PlatformRootedDir::open(parent_path)?,
    };
    let sname = spec
        .staging
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tname = spec
        .target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if parent.metadata(&format!("{sname}/{SENTINEL}"))?.is_none() {
        #[cfg(not(target_os = "macos"))]
        let container = staging::reopen(&parent, parent_path, &sname)?;
        #[cfg(target_os = "macos")]
        let container = match journal.fresh_authorities() {
            Some(auth) => auth.staging.try_clone()?,
            None => staging::reopen(&parent, parent_path, &sname)?,
        };
        container.durable_write(SENTINEL, b"placing\n", PublishOptions::DURABLE)?;
        crash_point(spec.seams.sentinel);
    }
    if journal.phase() != PHASE_PLACING {
        journal.record(PHASE_PLACING, None)?;
    }
    crash_point(spec.seams.placing);
    #[cfg(target_os = "macos")]
    journal.check_authorities(false)?;
    if parent.metadata(&format!("{sname}/tree"))?.is_some() {
        match spec.verb {
            Verb::Restore => pause_point("ws-restore:placing-before-rename"),
            Verb::New => pause_point("ws-new:placing-before-rename"),
        }
        journal.check_place()?;
        let over_empty = journal.replaces_an_empty_folder();
        if !over_empty && parent.metadata(&tname)?.is_some() {
            return Err(blocked(spec));
        }
        #[cfg(not(target_os = "macos"))]
        let container = staging::reopen(&parent, parent_path, &sname)?;
        #[cfg(target_os = "macos")]
        let container = match journal.fresh_authorities() {
            Some(auth) => {
                // The entry renamed is the held tree, a directory, not a
                // link to it or anything else put at its name.
                crate::darwin::held_at(auth.staging, "tree", auth.tree, "the staged tree")?;
                auth.staging.try_clone()?
            }
            None => staging::reopen(&parent, parent_path, &sname)?,
        };
        journal.check_container(&container)?;
        if let Err(err) = rename_tree(&container, &parent, &tname, over_empty) {
            return Err(if taken(&parent, &tname, over_empty)? {
                blocked(spec)
            } else {
                fail(
                    spec.verb.code("place-failed"),
                    format!(
                        "could not rename the tree to {}: {}{}; it is kept in {}",
                        spec.target.display(),
                        err.message,
                        staging::HELD_OPEN,
                        spec.staging.join("tree").display()
                    ),
                )
            });
        }
        #[cfg(target_os = "macos")]
        container.sync_directory("")?;
        let flushed = parent.sync_directory("").map_err(|err| {
            fail(
                spec.verb.code("placed-not-durable"),
                format!(
                    "the tree was placed at {} but its directory could not be synced ({})",
                    spec.target.display(),
                    err.message
                ),
            )
        })?;
        if !flushed {
            journal.not_flushed(parent_path)?;
        }
        crash_point(spec.seams.renamed);
    }
    journal.record(PHASE_PLACED, None)?;
    crash_point(spec.seams.placed);
    #[cfg(target_os = "macos")]
    journal.check_authorities(true)?;
    #[cfg(target_os = "macos")]
    if let Some(auth) = journal.fresh_authorities() {
        auth.staging.remove_entry(SENTINEL)?;
        parent.remove_empty_dir(&sname)?;
        parent.sync_directory("")?;
        return Ok(());
    }
    clear_staging(spec)
}

/// The folder `tree` of `container` renamed to `name` in `parent`, where
/// nothing is, or (`over_empty`) an empty folder, which it takes the place of
/// in one step (H194). Whatever else is there stays, and the rename fails.
pub(crate) fn rename_tree(
    container: &PlatformRootedDir,
    parent: &PlatformRootedDir,
    name: &str,
    over_empty: bool,
) -> Result<(), CheckpointError> {
    #[cfg(unix)]
    if over_empty {
        return container.rename_dir_over_empty_into("tree", parent, name);
    }
    #[cfg(not(unix))]
    let _ = over_empty;
    container.rename_noreplace_into("tree", parent, name)
}

/// Did [`rename_tree`] fail because of what is at `name`? Not when that is
/// the empty folder it was to replace: the error is about something else.
pub(crate) fn taken(
    parent: &PlatformRootedDir,
    name: &str,
    over_empty: bool,
) -> Result<bool, CheckpointError> {
    if parent.metadata(name)?.is_none() {
        return Ok(false);
    }
    let empty = || parent.open_child_root(name)?.root_entries();
    Ok(!(over_empty && empty().is_ok_and(|entries| entries.is_empty())))
}

/// Remove ckpt's marker from `tree` only if it is still the one this
/// operation wrote (`id`, `nonce`): judged on the open handle of the very
/// entry the unlink acts on (anything else, swapped in meanwhile, is put
/// back untouched). True when this operation's marker is gone.
pub(crate) fn remove_own_marker(tree: &PlatformRootedDir, id: &str, nonce: &str) -> bool {
    let marker = crate::registry::MARKER_FILE;
    let guard = |existing: checkpoint_fs::Existing<'_>| -> Result<(), CheckpointError> {
        use std::io::Read as _;
        let not_ours = || {
            fail(
                "ws/marker-not-ours",
                "the marker is not this operation's".to_string(),
            )
        };
        match existing {
            checkpoint_fs::Existing::File(file) => {
                let mut bytes = Vec::new();
                file.take(16 * 1024)
                    .read_to_end(&mut bytes)
                    .map_err(|_| not_ours())?;
                match crate::registry::Marker::parse(&bytes) {
                    Some(m) if m.workspace_id == id && m.marker_nonce == nonce => Ok(()),
                    _ => Err(not_ours()),
                }
            }
            _ => Err(not_ours()),
        }
    };
    tree.remove_entry_no_xdev_guarded(marker, &guard).is_ok()
        && !matches!(tree.metadata(marker), Ok(Some(_)))
}

/// A retained staging container that may hold a tree that was public keeps
/// that history in itself (finding 3): the `placing` sentinel, written
/// durably when it is missing (create-only: nothing there is replaced).
/// Every scan that names staging for removal skips a container holding it.
/// A container that is gone, or holds no tree, needs no mark. `Ok(false)`:
/// what is there is not ckpt's any more ([`staging::lost`]), so nothing is
/// written in it; the caller no longer names it.
pub(crate) fn keep_public_mark(container: &Path) -> Result<bool, CheckpointError> {
    if staging::lost(container).is_some() {
        return Ok(false);
    }
    let (Some(above), Some(name)) = (
        container.parent(),
        container.file_name().and_then(|n| n.to_str()),
    ) else {
        return Ok(true);
    };
    let opened =
        PlatformRootedDir::open(above).and_then(|parent| staging::reopen(&parent, above, name));
    let held = match opened {
        Ok(held) => held,
        Err(_) if staging::gone(container) => return Ok(true),
        Err(e) => return Err(e),
    };
    if held.metadata("tree")?.is_none() || held.metadata(SENTINEL)?.is_some() {
        return Ok(true);
    }
    // No-replace: an entry that appeared at the name since the look is kept
    // (whatever it is, it marks the container: the scans test the name).
    let written =
        held.durable_write_noreplace(SENTINEL, b"placing\n", None, PublishOptions::DURABLE);
    sentinel_settled(written.map(drop), || {
        held.metadata(SENTINEL).map(|m| m.is_some())
    })
    .map(|()| true)
}

/// The write's outcome, settled: EEXIST is success only when the sentinel
/// is there now. The write can fail EEXIST before publishing (its own
/// staging name taken), with nothing at the name (finding 2 of the third
/// implementation check): then the original error stands.
fn sentinel_settled(
    written: Result<(), CheckpointError>,
    present: impl FnOnce() -> Result<bool, CheckpointError>,
) -> Result<(), CheckpointError> {
    match written {
        Err(e) if e.code == "EEXIST" => match present()? {
            true => Ok(()),
            false => Err(e),
        },
        other => other,
    }
}

/// After placement: the sentinel goes, then S (empty but for it). What is not
/// ckpt's any more ([`staging::lost`]) stays, and keeps no tree that is placed
/// from being ready: the report says that it is left.
pub(crate) fn clear_staging(spec: &Spec<'_>) -> Result<(), CheckpointError> {
    if staging::lost(spec.staging).is_some() {
        return Ok(());
    }
    let parent_path = spec.target.parent().unwrap_or(spec.target);
    let parent = PlatformRootedDir::open(parent_path)?;
    let sname = spec
        .staging
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if parent.metadata(&format!("{sname}/tree"))?.is_some() {
        return Ok(());
    }
    #[cfg(windows)]
    if staging::carries_streams(spec.staging) {
        return Ok(());
    }
    if parent.metadata(&format!("{sname}/{SENTINEL}"))?.is_some() {
        parent.remove_entry(&format!("{sname}/{SENTINEL}"))?;
    }
    let _ = staging::remove_emptied(&parent, &sname);
    Ok(())
}

fn blocked(spec: &Spec<'_>) -> CheckpointError {
    if cfg!(target_os = "macos") && spec.verb == Verb::New {
        return fail(
            spec.verb.code("placing-blocked"),
            format!(
                "{} is occupied. The staged tree is still at {}",
                spec.target.display(),
                spec.staging.join("tree").display()
            ),
        );
    }
    fail(
        spec.verb.code("placing-blocked"),
        format!(
            "this workspace's tree was being placed and is still in {}, and {} is taken; \
             nothing was touched. Move one of them, then run the command again",
            spec.staging.join("tree").display(),
            spec.target.display()
        ),
    )
}

/// Step 10 (and every release): this operation's lock removed from every
/// admin directory carrying it, by exact content. What could not be
/// removed, with the one command that removes it by hand.
///
/// `wid`: the one this operation published ([`admin::find_own`]).
pub(crate) fn unlock(common: &Path, wid: &str, lock: &str) -> Vec<String> {
    let found = match admin::find_own(common, wid, lock).0 {
        Answer::Yes(found) => found,
        Answer::No => Vec::new(),
        Answer::Unknown(why) => {
            return vec![format!(
                "ckpt could not look for its own lock ({why}); the next ckpt command that writes \
                 to this workspace removes it"
            )]
        }
    };
    let mut left = Vec::new();
    for dir in found {
        if let Err(why) = admin::release_lock(&dir, lock) {
            left.push(format!(
                "ckpt could not remove its own lock from {} ({why}): {} removes it",
                dir.display(),
                crate::reclaim::advice::code(&admin::release_lock_command(&dir))
            ));
        }
    }
    left
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn error(errno: i32) -> CheckpointError {
        CheckpointError::io(
            std::io::Error::from_raw_os_error(errno),
            "stage placing",
            JsonObject::new(),
        )
    }

    /// Finding 2 of the third implementation check: EEXIST from the write
    /// counts only when the sentinel is there now.
    #[test]
    fn an_eexist_is_success_only_with_the_sentinel_there() {
        let eexist = || error(17);
        assert_eq!(eexist().code, "EEXIST");
        // Its own staging name taken, nothing at the sentinel's name.
        let absent = sentinel_settled(Err(eexist()), || Ok(false));
        assert_eq!(absent.unwrap_err().code, "EEXIST");
        // Something at the name: it marks the container.
        assert!(sentinel_settled(Err(eexist()), || Ok(true)).is_ok());
        // The look fails: that error, not success.
        let look = sentinel_settled(Err(eexist()), || Err(error(13)));
        assert_eq!(look.unwrap_err().code, "EACCES");
        // Any other failure stands, and is not looked past.
        let other = sentinel_settled(Err(error(28)), || panic!("not asked"));
        assert_eq!(other.unwrap_err().code, "ENOSPC");
        assert!(sentinel_settled(Ok(()), || panic!("not asked")).is_ok());
    }
}
