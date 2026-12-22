//! `ckpt protect`: every Git worktree of a project, whoever made it, is known
//! and saved (HAZARDS H213, H214).
//!
//! One run compares `git worktree list` with the registry. What is new is
//! registered and what was moved is followed, both as `ws adopt` does it; of
//! what Git no longer has the record becomes `removed`. Then each worktree in
//! which something changed is saved, as `ws save` does it. What a run saw is in
//! `workspaces/protect.json`, for the next run and for `ckpt protect status`.
//!
//! No program that makes, moves or removes a worktree is asked or stopped: there
//! is no Git hook, no lock and no file of ckpt's in the worktree, so one can go at
//! any moment. That ends the look at this one, and the next run settles it.
//! Nothing is deleted here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use checkpoint_format::error::refusal;
use checkpoint_format::{
    canonical_bytes, iso_ms_utc, parse_iso_ms_utc, parse_json_bytes, sha256_hex, CheckpointError,
    JsonObject, JsonValue,
};
use checkpoint_fs::ntfs::{real_path, same_path};
use checkpoint_fs::{ByteBudget, PlatformRootedDir, PublishOptions};
use checkpoint_history::StoreReader;
use checkpoint_store::seam::crash_point;

use crate::activity::{self, Activity};
use crate::git::{failure_line, run_raw};
use crate::reclaim::head_name;
use crate::registry::worktree::{had_id, ids_of, linked};
use crate::registry::{
    is_history, liveness, AdoptKind, AdoptRequest, Record, Registry, MARKER_FILE, REGISTRY_DIR,
    STATE_READY,
};
use crate::staging;

mod status;
pub use status::{Row, RowState, Status};

const HOUR: Duration = Duration::from_secs(3600);
/// How long after a look its answer counts: what changed since is not saved.
pub const FRESH: Duration = Duration::from_secs(15 * 60);
/// A file changed this short before a look can change again without another
/// change time.
const TICK: Duration = Duration::from_secs(2);

fn ms(at: SystemTime) -> i64 {
    let since = at.duration_since(SystemTime::UNIX_EPOCH);
    since.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn iso(at: SystemTime) -> String {
    iso_ms_utc(ms(at))
}

/// The folder of a project, which its store is in, and its repository's own Git
/// folder, where Git is asked: a bare repository has no other.
#[derive(Debug, Clone)]
pub struct Project {
    pub dir: PathBuf,
    pub common: PathBuf,
}

fn git_failed(why: &str) -> CheckpointError {
    refusal(
        "protect/git-failed",
        format!("Git did not say what is asked of it, so nothing was done: {why}"),
        JsonObject::new(),
    )
}

/// The Git folder of the repository that `dir` is in, and whether `dir` is in one
/// of its linked worktrees. `None`: it is in no repository.
pub fn repository(dir: &Path) -> Result<Option<(PathBuf, bool)>, CheckpointError> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-dir",
    ];
    let out = run_raw(dir, &[], &[], None, None, &args).map_err(|e| git_failed(&e.reason()))?;
    if out.code != 0 && out.stderr.contains("not a git repository") {
        return Ok(None);
    }
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let paths: Option<Vec<PathBuf>> = said.lines().map(|p| real_path(Path::new(p)).ok()).collect();
    match paths.as_deref() {
        Some([common, own]) if out.code == 0 => Ok(Some((common.clone(), !same_path(common, own)))),
        _ => Err(git_failed(failure_line(&out.stderr))),
    }
}

/// One entry of `git worktree list`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listed {
    /// `None`: it is not UTF-8.
    pub path: Option<PathBuf>,
    pub shown: String,
    pub head: Option<String>,
    pub detached: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
}

/// The top of the working tree that `dir` is in; `None` in a bare repository.
pub fn top(dir: &Path) -> Option<PathBuf> {
    let out = run_raw(dir, &[], &[], None, None, &["rev-parse", "--show-toplevel"]).ok()?;
    let said = String::from_utf8(out.stdout)
        .ok()
        .filter(|_| out.code == 0)?;
    real_path(Path::new(said.trim_end_matches('\n'))).ok()
}

/// The store that the worktree which `dir` is in was registered in.
pub fn registered_in(dir: &Path) -> Option<PathBuf> {
    linked(&top(dir)?)
        .ok()??
        .store
        .filter(|store| store.is_dir())
}

/// The linked worktrees that Git has of `project`.
pub fn worktrees(project: &Project) -> Result<Vec<Listed>, CheckpointError> {
    let args = ["worktree", "list", "--porcelain", "-z"];
    let mut why = String::new();
    // Git gives up when a worktree is removed while it looks at them.
    for _ in 0..5 {
        let out = run_raw(&project.common, &[], &[], None, None, &args);
        let out = out.map_err(|e| git_failed(&e.reason()))?;
        if out.code == 0 {
            // The first is the main one, or the bare repository.
            return Ok(parse(&out.stdout).into_iter().skip(1).collect());
        }
        why = failure_line(&out.stderr).to_owned();
    }
    Err(git_failed(&why))
}

fn parse(out: &[u8]) -> Vec<Listed> {
    let mut all: Vec<Listed> = Vec::new();
    for line in out.split(|&b| b == 0) {
        let at = line.iter().position(|&b| b == b' ').unwrap_or(line.len());
        let rest = line.get(at + 1..).unwrap_or_default();
        let shown = String::from_utf8_lossy(rest).into_owned();
        if &line[..at] == b"worktree" {
            all.push(Listed {
                path: std::str::from_utf8(rest).ok().map(PathBuf::from),
                shown,
                ..Listed::default()
            });
            continue;
        }
        let Some(entry) = all.last_mut() else {
            continue;
        };
        match &line[..at] {
            b"HEAD" => entry.head = Some(shown),
            b"detached" => entry.detached = true,
            b"locked" => entry.locked = Some(shown),
            b"prunable" => entry.prunable = Some(shown),
            _ => {}
        }
    }
    all
}

/// One look at the worktrees of a project, with what saves one.
pub struct Run<'a> {
    pub registry: &'a Registry,
    pub project: &'a Project,
    pub project_id: Option<&'a str>,
    /// `ws save` of a workspace.
    #[allow(clippy::type_complexity)]
    pub save: &'a dyn Fn(&Record) -> Result<crate::reclaim::SaveOutcome, CheckpointError>,
}

/// What a run did.
#[derive(Debug, Default)]
pub struct Done {
    pub rows: Vec<Row>,
    /// Workspaces that became [`STATE_REMOVED`].
    pub removed: Vec<Record>,
    pub registered: usize,
    pub saved: usize,
}

impl Run<'_> {
    /// Look at every worktree, or at the one that `only` is in.
    pub fn go(&self, only: Option<&Path>) -> Result<Done, CheckpointError> {
        let _lock = self.registry.protect_lock()?;
        let started = SystemTime::now();
        let listed = worktrees(self.project)?;
        let before = Status::read(self.registry).unwrap_or_default();
        let rules = self.rules();
        let mut done = Done::default();
        let is_asked = |at: &&Listed| match (only, &at.path) {
            (None, _) => true,
            (Some(only), Some(path)) => checkpoint_fs::ntfs::path_within(only, path),
            (Some(_), None) => false,
        };
        let records = self.registry.list()?.records;
        // First those that say which workspace they are. One that was moved is
        // followed then, before another one at its old path is looked at.
        let mut asked: Vec<&Listed> = listed.iter().filter(is_asked).collect();
        asked.sort_by_key(|at| !at.path.as_deref().is_some_and(says_which));
        for at in asked {
            let old = before
                .row(&at.shown)
                .filter(|_| rules.is_some() && before.rules == rules);
            let row = self.one(at, &listed, &records, old, &mut done);
            done.rows.push(row);
        }
        let order = |row: &Row| listed.iter().position(|at| at.shown == row.path); // real-path: as Git wrote both
        done.rows.sort_by_cached_key(order);
        look_at_detached(self.project, &listed, &mut done.rows);
        if only.is_none() {
            let settled = done
                .rows
                .iter()
                .all(|row| row.state != RowState::NotProtected);
            self.settle_removed(&listed, settled, &mut done)?;
        }
        crash_point("protect:done-status-unwritten");
        let status = Status {
            last_run_at: if only.is_none() {
                Some(iso(started))
            } else {
                before.last_run_at
            },
            rules,
            rows: match only {
                None => done.rows.clone(),
                Some(_) => {
                    let is_new = |old: &Row| done.rows.iter().any(|row| row.path == old.path); // real-path: as Git wrote both
                    let kept = before.rows.into_iter().filter(|old| !is_new(old));
                    kept.chain(done.rows.iter().cloned()).collect()
                }
            },
        };
        status.write(self.registry)?;
        Ok(done)
    }

    /// What a save leaves out is not told by the worktree alone: another ckpt, or
    /// another `.ckptignore` of the project, looks at everything again.
    /// `None`: cannot be told, which is never the same as before.
    fn rules(&self) -> Option<String> {
        let read = PlatformRootedDir::open(&self.project.dir)
            .and_then(|dir| dir.read_file_bounded(checkpoint_capture::IGNORE_FILE, BUDGET));
        let text = read.ok()?.unwrap_or_default();
        Some(format!(
            "{} {}",
            env!("CARGO_PKG_VERSION"),
            sha256_hex(&text)
        ))
    }

    fn one(
        &self,
        at: &Listed,
        listed: &[Listed],
        records: &[Record],
        old: Option<&Row>,
        done: &mut Done,
    ) -> Row {
        let now = SystemTime::now();
        let mut row = Row::new(&at.shown, iso(now));
        let Some(tree) = &at.path else {
            return row.refused("its path is not UTF-8, which the registry cannot hold");
        };
        let known = |r: &&Record| same_path(Path::new(&r.path), tree) && !is_history(&r.state);
        if let Some(record) = records.iter().find(known) {
            row.is_of(self.registry, record, old);
            if record.state != STATE_READY {
                return row.left_alone(&format!("it is {}, see `ckpt ws list`", record.state));
            }
        }
        // Git writes this while `git worktree add` runs.
        if at.locked.as_deref() == Some("initializing") {
            return row.refused("Git is still making it, or was stopped while it did");
        }
        if staging::gone(tree) {
            return row.refused(&not_there(at));
        }
        let registered = match self.registered(tree, records, done) {
            Ok(record) => record,
            Err(err) => return row.failed(tree, &err),
        };
        row.is_of(self.registry, &registered, old);
        if registered.released_at.is_some() {
            return row.left_alone("it is released: ckpt saves it before it reclaims it");
        }
        let look = activity::look(tree);
        if old.is_some_and(|old| !needs_save(old, &row, &look, now)) {
            row.state = RowState::Protected;
            return row;
        }
        match (self.save)(&registered) {
            Err(err) => row.failed(tree, &err),
            // Of one that was being deleted, only a part may have been saved.
            Ok(_) if !self.still_is(tree, &registered) => {
                row.is_of(self.registry, &registered, None);
                row.refused("it went away, or was changed for another, while it was being saved")
            }
            Ok(saved) => {
                done.saved += usize::from(!saved.receipt.unchanged);
                row.left_out = left_out(tree, listed, &saved.receipt);
                row.checkpoint = Some(saved.receipt.checkpoint_id);
                row.saved_at = Some(row.checked_at.clone());
                row.digest = settled(&look, now).then(|| format!("{:016x}", look.digest));
                row.state = RowState::Protected;
                row
            }
        }
    }

    /// The workspace that the worktree at `tree` is, registered if it was not.
    fn registered(
        &self,
        tree: &Path,
        records: &[Record],
        done: &mut Done,
    ) -> Result<Record, CheckpointError> {
        let ours = |common: &Path| same_path(common, &self.project.common);
        let Some(git) = linked(tree)?.filter(|git| ours(&git.common)) else {
            return Err(refusal(
                "protect/not-linked",
                "its .git does not lead to this repository's folder of it (`git worktree repair` \
                 can mend that)",
                JsonObject::new(),
            ));
        };
        let known = |r: &&Record| r.state == STATE_READY && git.is_known_as(r);
        if let Some(record) = records.iter().find(known) {
            let named_here = git
                .store
                .as_deref()
                .is_some_and(|at| self.registry.is_at(at));
            let there = same_path(Path::new(&record.path), tree) && liveness(record).is_ok();
            if named_here && there {
                return Ok(record.clone());
            }
        }
        let adopted = self.registry.adopt_by_id(AdoptRequest {
            tree,
            name: None,
            project_id: self.project_id,
        })?;
        let is_new = matches!(
            adopted.kind,
            AdoptKind::Registered | AdoptKind::Copied { .. }
        );
        done.registered += usize::from(is_new);
        crash_point("protect:registered-unsaved");
        Ok(adopted.record)
    }

    fn still_is(&self, tree: &Path, record: &Record) -> bool {
        let git = linked(tree).ok().flatten();
        git.is_some_and(|git| git.is_known_as(record)) && liveness(record).is_ok()
    }

    /// Close the records of the worktrees that Git no longer has. `settled`: all
    /// that it has are known by now, so none of them is one of these, moved.
    fn settle_removed(
        &self,
        listed: &[Listed],
        settled: bool,
        done: &mut Done,
    ) -> Result<(), CheckpointError> {
        // One that cannot be read can be any of them.
        let Ok(ids) = ids_of(&self.project.common) else {
            return Ok(());
        };
        for record in self.registry.list()?.records {
            if !unlisted(self.project, &record, listed) || ids.contains_key(&record.workspace_id) {
                continue;
            }
            if !staging::gone(Path::new(&record.path)) {
                let mut row = Row::new(&record.path, iso(SystemTime::now()));
                row.is_of(self.registry, &record, None);
                done.rows.push(row.refused(
                    "Git no longer has this worktree, but its folder is still there: `ckpt ws \
                     save` with its name saves it",
                ));
                continue;
            }
            if !had_id(&record) && !settled {
                continue;
            }
            let removed = self
                .registry
                .update("protect", &record.workspace_id, |now| {
                    let same = now.state == STATE_READY && now.marker_nonce == record.marker_nonce;
                    if !same || !same_path(Path::new(&now.path), Path::new(&record.path)) {
                        return Err(refusal("ws/busy", "it changed", JsonObject::new()));
                    }
                    self.registry.set_removed(now);
                    Ok(())
                });
            // Changed meanwhile, or another project's: not for this run to say.
            done.removed.extend(removed.ok().map(|(record, ())| record));
        }
        Ok(())
    }
}

/// The commits that only a detached HEAD names go with the worktree: ckpt
/// saves files, not commits.
fn look_at_detached(project: &Project, listed: &[Listed], rows: &mut [Row]) {
    let commits = listed.iter().filter(|at| at.detached);
    let commits: BTreeSet<&str> = commits.filter_map(|at| at.head.as_deref()).collect();
    if commits.is_empty() {
        return;
    }
    let mut args = vec!["rev-list"];
    args.extend(&commits);
    args.extend(["--not", "--glob=refs/*"]);
    let out = run_raw(&project.common, &[], &[], None, None, &args);
    let loose = out.ok().filter(|out| out.code == 0);
    let loose = loose.map(|out| String::from_utf8_lossy(&out.stdout).into_owned());
    let loose: Option<BTreeSet<&str>> = loose.as_ref().map(|out| out.lines().collect());
    for row in rows {
        let at = listed.iter().find(|at| at.shown == row.path); // real-path: as Git wrote both
        if let Some(commit) = at.filter(|at| at.detached).and_then(|at| at.head.clone()) {
            row.held = loose.as_ref().map(|loose| !loose.contains(commit.as_str()));
            row.detached_at = Some(commit);
        }
    }
}

/// Has the worktree at `tree` an id or a marker?
fn says_which(tree: &Path) -> bool {
    let id = linked(tree).ok().flatten().and_then(|git| git.id);
    id.is_some() || !staging::gone(&tree.join(MARKER_FILE))
}

/// What a save says it has not, but for the worktrees that have a row of their
/// own.
fn left_out(tree: &Path, listed: &[Listed], saved: &crate::reclaim::SaveReceipt) -> Vec<String> {
    let has_row = |path: &str| {
        let path = tree.join(path);
        let mut all = listed.iter().filter_map(|at| at.path.as_deref());
        all.any(|at| same_path(at, &path))
    };
    let mut all = Vec::new();
    for notice in &saved.notices {
        let nested = notice.code == "files/nested-worktree-skipped";
        let own = notice
            .rows
            .iter()
            .filter(|(path, _)| nested && has_row(path))
            .count();
        if own == notice.total_skipped && own > 0 {
            continue;
        }
        let rows = notice
            .rows
            .iter()
            .filter(|(path, _)| !(nested && has_row(path)));
        let what: Vec<String> = rows
            .map(|(path, kind)| format!("{path} ({kind})"))
            .collect();
        all.push(format!("{} [{}]", what.join(", "), notice.code));
    }
    all
}

/// Is `record` ready, known to be a worktree of `project`, and not in `listed`?
fn unlisted(project: &Project, record: &Record, listed: &[Listed]) -> bool {
    let git_dir = record.worktree.as_ref().and_then(|w| w.git_dir.as_deref());
    let common = match (git_dir, &record.create) {
        (Some(git_dir), _) => Path::new(git_dir).parent().and_then(Path::parent),
        (None, Some(create)) => Some(Path::new(create.common_dir.as_str())),
        (None, None) => None,
    };
    let is_at = |at: &Listed| {
        at.path
            .as_deref()
            .is_some_and(|p| same_path(p, Path::new(&record.path)))
    };
    record.state == STATE_READY
        && common.is_some_and(|common| same_path(common, &project.common))
        && !listed.iter().any(is_at)
}

fn not_there(at: &Listed) -> String {
    let reason = |what: &str, why: &Option<String>| match why.as_deref() {
        None => String::new(),
        Some("") => format!(". {what}"),
        Some(why) => format!(". {what}: {why}"),
    };
    format!(
        "Git has it, but its folder is not there: deleted by hand, moved, or on a disk that is \
         not attached{}{}",
        reason("Git has it locked", &at.locked),
        reason("Git would prune it", &at.prunable)
    )
}

/// Did nothing change so shortly before the look at `now` that a later change
/// could look the same? Not known where something could not be looked at.
fn settled(look: &Activity, now: SystemTime) -> bool {
    let age = look
        .newest_change
        .as_ref()
        .and_then(|(at, _)| now.duration_since(*at).ok());
    look.unreadable == 0 && look.other_mounts == 0 && age.is_some_and(|age| age > TICK)
}

/// Is a save due of the worktree of `row`, of which `old` is the last run's? The
/// look at the change times only puts one off: it does not see every change, so
/// one in which something changed this week is saved once a day whatever it says.
fn needs_save(old: &Row, row: &Row, look: &Activity, now: SystemTime) -> bool {
    let saved = old.saved_at.as_deref().and_then(parse_iso_ms_utc);
    // Saved later than now: the clock was set back.
    let Some(since) = saved.map(|at| ms(now) - at).filter(|since| *since >= 0) else {
        return true;
    };
    let this_week = look.idle_for(now).is_none_or(|idle| idle < 7 * 24 * HOUR);
    old.workspace_id != row.workspace_id
        || old.checkpoint != row.checkpoint
        || old.digest.as_ref() != Some(&format!("{:016x}", look.digest))
        || !settled(look, now)
        || (this_week && since >= 24 * 3_600_000)
}

const BUDGET: ByteBudget = ByteBudget {
    role: "protect-status",
    bytes: 64 * 1024 * 1024,
};

/// The last save on the workspace's own head, and when it was made.
fn last_save(registry: &Registry, record: &Record) -> Option<(String, String)> {
    let reader = StoreReader::new(registry.store());
    let id = reader
        .resolve(Some(head_name(&record.workspace_id)))
        .ok()?
        .id;
    let read = reader
        .records
        .read(&checkpoint_format::RecordId::new(&id).ok()?);
    let at = read.ok()?.ts()?.to_owned();
    Some((id, at))
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
