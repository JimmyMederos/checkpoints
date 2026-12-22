//! `ckpt protect`: every Git worktree of a project, whoever made it, is known
//! and saved (HAZARDS H213, H214).
//!
//! One run compares `git worktree list` with the registry. What is new is
//! registered and what was moved is followed, both as `ws adopt` does it; of
//! what Git no longer has the record becomes `removed`. Then each worktree in
//! which something changed is saved, as `ws save` does it. What a run saw is in
//! `workspaces/protect.json`, by workspace, for the next one. `ckpt protect status`
//! is the same look, which saves nothing.
//!
//! No program that makes, moves or removes a worktree is asked or stopped: there
//! is no Git hook, no lock and no file of ckpt's in the worktree, so one can go at
//! any moment. That ends the look at this one, and the next run settles it.
//! Nothing is deleted here.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use checkpoint_capture::ignore::{is_ignored, IgnoreSet};
use checkpoint_capture::{size_report, SizeReportRequest};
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
use crate::policy::{self, PolicySource};
use crate::reclaim::head_name;
use crate::registry::worktree::{had_id, is_linked, linked, place_of, resolved};
use crate::registry::{
    is_history, liveness, AdoptKind, AdoptRequest, Record, Registry, MARKER_FILE, REGISTRY_DIR,
    STATE_CREATING, STATE_READY, STATE_RECLAIMING, STATE_RECYCLING, STATE_REMOVED, STATE_RESTORING,
};
use crate::staging;

mod status;
pub use status::{Row, RowState};
use status::{Saw, Seen};

const DAY: Duration = Duration::from_secs(24 * 3600);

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

/// The linked worktrees that Git has of `project`.
pub fn worktrees(project: &Project) -> Result<Vec<Listed>, CheckpointError> {
    let args = ["worktree", "list", "--porcelain", "-z"];
    let mut why = String::new();
    // Git gives up when a worktree is removed while it looks at them.
    for _ in 0..5 {
        let out = run_raw(&project.common, &[], &[], None, None, &args);
        let out = out.map_err(|e| git_failed(&e.reason()))?;
        if out.code == 0 {
            return linked_ones(&out.stdout);
        }
        why = failure_line(&out.stderr).to_owned();
    }
    Err(git_failed(&why))
}

/// Of the list `out`, all but the first: the main worktree, or the bare
/// repository, which every list has.
fn linked_ones(out: &[u8]) -> Result<Vec<Listed>, CheckpointError> {
    let mut all = parse(out);
    if all.is_empty() {
        return Err(git_failed("its list of worktrees is empty"));
    }
    all.remove(0);
    for at in &mut all {
        at.path = at.path.as_deref().map(resolved);
    }
    Ok(all)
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

/// How much there is to save in a folder, and in which of its folders most is.
pub struct Size {
    pub bytes: f64,
    pub most: Option<(String, f64)>,
}

/// What the first save of `tree`, a folder of `project` or a worktree of it,
/// will have. It is asked before there is a store, which can only be said of a
/// `tree` with the rules that it has once the project was saved.
pub fn size_of(project: &Path, tree: &Path) -> Result<Size, CheckpointError> {
    let store = |dir: &Path| dir.join(".checkpoints");
    let mut rules = policy::resolve(tree, &store(tree))?;
    let of_project = project.join(checkpoint_capture::IGNORE_FILE);
    if rules.source != PolicySource::Tree && !staging::gone(&of_project) {
        rules = policy::resolve(project, &store(project))?;
    }
    let request = SizeReportRequest {
        store_root: Some(store(project)),
        ignore: Some(rules.ignore),
        limit: 1.0,
        ..SizeReportRequest::default()
    };
    let report = size_report(tree, &PlatformRootedDir::open(tree)?, request)?;
    let most = report.directories.first();
    Ok(Size {
        bytes: report.total_bytes.get(),
        most: most.map(|row| (row.path.clone(), row.bytes.get())),
    })
}

/// `ws save` of a workspace.
pub type Save<'a> = &'a dyn Fn(&Record) -> Result<crate::reclaim::SaveOutcome, CheckpointError>;

/// One look at the worktrees of a project.
pub struct Run<'a> {
    pub registry: &'a Registry,
    pub project: &'a Project,
    pub project_id: Option<&'a str>,
    /// `None`: this only looks, and changes nothing.
    pub save: Option<Save<'a>>,
}

/// What a run did, or what a look saw.
#[derive(Debug, Default)]
pub struct Done {
    pub rows: Vec<Row>,
    /// Workspaces that became [`STATE_REMOVED`].
    pub removed: Vec<Record>,
    pub registered: usize,
    pub saved: usize,
    /// When the last run over all worktrees began.
    pub last_run_at: Option<String>,
}

impl Run<'_> {
    /// Look at every worktree, or at the one that `only` is in.
    pub fn go(&self, only: Option<&Path>) -> Result<Done, CheckpointError> {
        let lock = self.save.map(|_| self.registry.protect_lock());
        let _lock = lock.transpose()?;
        let started = SystemTime::now();
        let listed = worktrees(self.project)?;
        let mut seen = Seen::read(self.registry);
        let common = self.project.common.to_string_lossy().into_owned();
        let mut done = Done {
            last_run_at: seen.runs.get(&common).cloned(),
            ..Done::default()
        };
        let is_asked = |at: &&Listed| match (only, &at.path) {
            (None, _) => true,
            (Some(only), Some(path)) => checkpoint_fs::ntfs::path_within(only, path),
            (Some(_), None) => false,
        };
        let mut records = self.registry.list()?.records;
        // Last those without a marker where a workspace was: that is followed to
        // where it was moved, before another worktree at its old path is looked at.
        let mut asked: Vec<&Listed> = listed.iter().filter(is_asked).collect();
        let is_last = |tree: &PathBuf| {
            staging::gone(&tree.join(MARKER_FILE)) && records.iter().any(|r| is_here(r, tree))
        };
        asked.sort_by_cached_key(|at| at.path.as_ref().is_some_and(is_last));
        for at in asked {
            let row = self.one(at, &listed, &mut records, &mut seen, &mut done);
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
        if self.save.is_none() {
            return Ok(done);
        }
        // All of them, whatever step of this run found it out.
        let was_removed = |record: &Record| {
            let mut same = records
                .iter()
                .filter(|r| r.workspace_id == record.workspace_id);
            same.any(|r| r.state == STATE_REMOVED)
        };
        let now = self.registry.list()?.records;
        let removed = now.iter().filter(|r| r.state == STATE_REMOVED);
        done.removed = removed.filter(|r| !was_removed(r)).cloned().collect();
        crash_point("protect:done-status-unwritten");
        if only.is_none() {
            done.last_run_at = Some(iso(started));
            seen.runs.insert(common, iso(started));
        }
        let is_live = |id: &String| {
            let mut same = now.iter().filter(|r| r.workspace_id == *id);
            same.any(|r| !is_history(&r.state))
        };
        seen.saves.retain(|id, _| is_live(id));
        seen.write(self.registry)?;
        Ok(done)
    }

    /// No reclaim of `record` can begin while this is held, and none is at work.
    fn hold(&self, record: &Record) -> Result<std::fs::File, CheckpointError> {
        self.registry.reclaim_lock(&record.workspace_id)
    }

    fn one(
        &self,
        at: &Listed,
        listed: &[Listed],
        records: &mut [Record],
        seen: &mut Seen,
        done: &mut Done,
    ) -> Row {
        let now = SystemTime::now();
        let mut row = Row::new(&at.shown);
        let Some(tree) = &at.path else {
            return row.refused("its path is not UTF-8, which the registry cannot hold");
        };
        // Before anything in the tree is opened: a reclaim would take that for a
        // sign that the worktree is in use again.
        let mut held = Vec::new();
        for record in records.iter_mut().filter(|r| is_here(r, tree)) {
            if self.save.is_none() && record.released_at.is_none() {
                continue;
            }
            match self.hold(record) {
                Ok(lock) => held.push((record.workspace_id.clone(), lock)),
                Err(err) => {
                    row.is_of(self.registry, record);
                    return row.left_alone(&err.message);
                }
            }
            // As the reclaim left it that was at work until now.
            *record = self
                .registry
                .read(&record.workspace_id)
                .unwrap_or(record.clone());
        }
        if let Some(record) = records.iter().find(|r| is_at_work_on(r, tree)) {
            row.is_of(self.registry, record);
            return row.left_alone(&format!("it is {}, see `ckpt ws list`", record.state));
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
        row.is_of(self.registry, &registered);
        // One that was new, or was moved here.
        let is_held = held.iter().any(|(id, _)| *id == registered.workspace_id);
        let _held = match self
            .save
            .filter(|_| !is_held)
            .map(|_| self.hold(&registered))
        {
            Some(Err(err)) => return row.left_alone(&err.message),
            lock => lock,
        };
        // What a save leaves out can be something else each time, also where
        // nothing changed in the worktree: by the project's `.ckptignore`, or by
        // what Git tracks and ignores.
        let left_out_now = match policy::resolve(tree, self.registry.store()) {
            Ok(policy) => policy.ignore,
            Err(err) => return row.failed(tree, &err),
        };
        let look = activity::look(tree, &left_out_now);
        let saw = seen.saves.get(&registered.workspace_id);
        if let Some(saw) = saw.filter(|saw| row.checkpoint.as_ref() == Some(&saw.checkpoint)) {
            row.saved_at = Some(saw.saved_at.clone());
            row.left_out = saw.left_out.clone();
        }
        let unsaved = match saw {
            _ if row.checkpoint.is_none() => Some("it was never saved".to_string()),
            None => Some("no look of a run is known that this one can be compared with".into()),
            Some(saw) => unsaved(saw, &row, &look, &rules(&left_out_now), now),
        };
        let Some(save) = self.save else {
            return match unsaved {
                Some(why) => row.refused(&format!("{why}; `ckpt protect --run` saves it")),
                None => row.protected(),
            };
        };
        if unsaved.is_none() && saw.is_some_and(|saw| !is_save_due(&saw.saved_at, &look, now)) {
            return row.protected();
        }
        match save(&registered) {
            Err(err) => row.failed(tree, &err),
            // Of one that was being deleted, only a part may have been saved.
            Ok(_) if !self.still_is(tree, &registered) => {
                row.is_of(self.registry, &registered);
                row.refused("it went away, or was changed for another, while it was being saved")
            }
            Ok(saved) => {
                done.saved += usize::from(!saved.receipt.unchanged);
                let ignored = &saved.policy.ignore;
                row.left_out = left_out(tree, listed, ignored, &saved.receipt);
                row.checkpoint = Some(saved.receipt.checkpoint_id.clone());
                row.saved_at = Some(iso(now));
                // The look was before the save: what changed meanwhile is seen by
                // the next one.
                let same = ignored.patterns() == left_out_now.patterns();
                let saw = Saw {
                    checkpoint: saved.receipt.checkpoint_id,
                    saved_at: iso(now),
                    left_out: row.left_out.clone(),
                    digest: (same && settled(&look, now)).then(|| digest(&look)),
                    rules: rules(ignored),
                };
                seen.saves.insert(registered.workspace_id, saw);
                row.protected()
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
            self.registry.refuse_unless_ours(record)?;
            let named_here = git
                .store
                .as_deref()
                .is_some_and(|at| self.registry.is_at(at));
            let there = same_path(Path::new(&record.path), tree) && liveness(record).is_ok();
            if named_here && there {
                return Ok(record.clone());
            }
        }
        if self.save.is_none() {
            return Err(refusal(
                "protect/not-known",
                "ckpt does not know it yet, or not at this path; `ckpt protect --run` registers it",
                JsonObject::new(),
            ));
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
        for record in self.registry.list()?.records {
            if !unlisted(self.project, &record, listed) {
                continue;
            }
            let mut row = Row::new(&record.path);
            row.is_of(self.registry, &record);
            match place_of(&record) {
                Ok(None) => {}
                // It was moved, and that was not followed: its row says why.
                Ok(Some(_)) => continue,
                Err(err) => {
                    done.rows.push(row.refused(&err.message));
                    continue;
                }
            }
            if !staging::gone(Path::new(&record.path)) {
                done.rows.push(row.refused(
                    "Git no longer has this worktree, but its folder is still there: `ckpt ws \
                     save` with its name saves it",
                ));
                continue;
            }
            if self.save.is_none() {
                done.rows.push(row.refused(
                    "Git no longer has it: it was removed since the last run, and what changed \
                     between its save and that is not known",
                ));
                continue;
            }
            if !had_id(&record) && !settled {
                continue;
            }
            // Changed meanwhile, or another project's: not for this run to say.
            let _ = self
                .registry
                .update("protect", &record.workspace_id, |now| {
                    let same = now.state == STATE_READY && now.marker_nonce == record.marker_nonce;
                    if !same || !same_path(Path::new(&now.path), Path::new(&record.path)) {
                        return Err(refusal("ws/busy", "it changed", JsonObject::new()));
                    }
                    self.registry.refuse_unless_ours(now)?;
                    self.registry.set_removed(now);
                    Ok(())
                });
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

/// Is the tree of `record` at `tree`, or was before a reclaim that is at work?
fn is_here(record: &Record, tree: &Path) -> bool {
    [STATE_READY, STATE_RECLAIMING].contains(&record.state.as_str())
        && same_path(Path::new(&record.path), tree)
}

/// Is a command of ckpt's at work on `record`, and the worktree at `tree` its? One
/// that is reclaimed, or waits in the trash area, has its tree elsewhere, and then
/// Git can have made another worktree at its path.
fn is_at_work_on(record: &Record, tree: &Path) -> bool {
    let is_here = |path: &str| same_path(Path::new(path), tree);
    let target = record.restore.as_ref().map(|op| op.target.as_str());
    match record.state.as_str() {
        STATE_CREATING | STATE_RECYCLING => is_here(&record.path),
        STATE_RESTORING => is_here(&record.path) || target.is_some_and(is_here),
        state if state == STATE_READY || is_history(state) => false,
        _ => is_here(&record.path) && (staging::gone(tree) || liveness(record).is_ok()),
    }
}

/// What a save says it has not, but for the worktrees that have a row of their
/// own.
fn left_out(
    tree: &Path,
    listed: &[Listed],
    ignored: &IgnoreSet,
    saved: &crate::reclaim::SaveReceipt,
) -> Vec<String> {
    // Those that the save met: it goes into none, nor into what it leaves out.
    let is_met = |at: &&Path| {
        let Some(rel) = at.strip_prefix(tree).ok().and_then(Path::to_str) else {
            return false;
        };
        let above = || at.ancestors().skip(1).take_while(|dir| *dir != tree);
        !rel.is_empty()
            && !is_ignored(rel, ignored)
            && !staging::gone(&at.join(".git"))
            && !above().any(is_linked)
    };
    let listed = listed.iter().filter_map(|at| at.path.as_deref());
    let own: Vec<&Path> = listed.filter(is_met).collect();
    let mut all = Vec::new();
    for notice in &saved.notices {
        let nested = notice.code == "files/nested-worktree-skipped";
        let has_row = |path: &str| nested && own.iter().any(|at| same_path(at, &tree.join(path)));
        let rows = notice.rows.iter().filter(|(path, _)| !has_row(path));
        let mut what: Vec<String> = rows
            .map(|(path, kind)| format!("{path} ({kind})"))
            .collect();
        // A notice names only the first few.
        let own = if nested { own.len() } else { 0 };
        let more = notice.total_skipped.saturating_sub(own + what.len());
        if more > 0 {
            what.push(format!("{more} more"));
        }
        if !what.is_empty() {
            all.push(format!("{} [{}]", what.join(", "), notice.code));
        }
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

/// What a save of this ckpt's leaves out by `ignored`, in short.
fn rules(ignored: &IgnoreSet) -> String {
    let all = format!("{} {:?}", env!("CARGO_PKG_VERSION"), ignored.patterns());
    sha256_hex(all.as_bytes())
}

fn digest(look: &Activity) -> String {
    format!("{:016x}", look.digest)
}

/// Did nothing change so shortly before the look at `now` that a later change
/// could look the same? Not known where something could not be looked at.
fn settled(look: &Activity, now: SystemTime) -> bool {
    let Some((at, _)) = &look.newest_change else {
        return false;
    };
    // Linux has a new change time every 10 ms or sooner. A disk that writes down
    // no part of a second has one every 2 seconds, or sooner.
    let whole = ms(*at) % 1000 == 0;
    let tick = Duration::from_millis(if whole { 2000 } else { 20 });
    let age = now.duration_since(*at);
    look.unreadable == 0 && look.other_mounts == 0 && age.is_ok_and(|age| age > tick)
}

/// Why it cannot be said that the save of `row` has what is in its worktree,
/// where a run saw `saw`. `None`: nothing changed since, as far as the change
/// times say.
fn unsaved(saw: &Saw, row: &Row, look: &Activity, rules: &str, now: SystemTime) -> Option<String> {
    let cannot = |why: &str| {
        Some(format!(
            "whether something changed since its save cannot be told: {why}"
        ))
    };
    if row.checkpoint.as_ref() != Some(&saw.checkpoint) {
        return cannot("its last save was not made by a run");
    }
    if rules != saw.rules {
        return cannot(
            "a save leaves out something else now, by .ckptignore or by what is build output",
        );
    }
    if let Some(path) = look.unreadable_sample.first() {
        return cannot(&format!("{path} cannot be looked at"));
    }
    if look.other_mounts > 0 {
        return cannot("a part of it is on another disk");
    }
    let Some(digest_then) = &saw.digest else {
        return cannot("files changed just before that");
    };
    if *digest_then != digest(look) {
        let last = look.newest_change.as_ref().map(|(_, path)| path.as_str());
        return Some(format!(
            "changed since its save, last {}",
            last.unwrap_or("something")
        ));
    }
    if !settled(look, now) || parse_iso_ms_utc(&saw.saved_at).is_none_or(|at| at > ms(now)) {
        return cannot("the clock was set back");
    }
    None
}

/// The change times do not show every change, so a worktree is saved now and
/// then whatever they say: once a day when something changed in it this week,
/// else once a week.
fn is_save_due(saved_at: &str, look: &Activity, now: SystemTime) -> bool {
    let this_week = look.idle_for(now).is_none_or(|idle| idle < 7 * DAY);
    let wait = if this_week { DAY } else { 7 * DAY };
    let since = parse_iso_ms_utc(saved_at).and_then(|at| u64::try_from(ms(now) - at).ok());
    since.is_none_or(|since| Duration::from_millis(since) >= wait)
}

const BUDGET: ByteBudget = ByteBudget {
    role: "protect-seen",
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
