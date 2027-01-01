//! Join Git's live list with the registry. Paths locate possible records,
//! never establish workspace identity or consent.
use super::*;
use checkpoint_format::{canonical_bytes, sha256_hex, RecordId};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::StoreReader;
use checkpoint_workspace::activity;
use std::fs;

mod scan;

pub(super) struct Repo {
    pub project: Project,
    pub store_exists: bool,
    pub errors: Vec<String>,
    pub(super) records: Vec<Record>,
    pub(super) listed: Vec<protect::Listed>,
}

#[derive(Default)]
pub(super) struct Plan {
    pub ownership_key: String,
    pub history_find: Option<String>,
    pub context: Option<context::Source>,
    pub projects: Vec<Repo>,
    pub unavailable: Vec<(String, String)>,
    pub rows: Vec<Row>,
}

pub(super) struct Reason {
    pub code: &'static str,
    pub message: String,
    pub unknown: bool,
}

pub(super) struct Row {
    pub signals: context::Signals,
    pub project: usize,
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub record: Option<Record>,
    pub ownership: &'static str,
    pub released: Option<&'static str>,
    pub reasons: Vec<Reason>,
    pub facts: Option<inventory::Facts>,
    pub idle: Option<Duration>,
    pub checkpoint: Option<String>,
    pub selection: Option<String>,
    pub held: usize,
    pub unreadable: Option<usize>,
}

impl Repo {
    pub(super) fn history_count(&self) -> usize {
        self.records
            .iter()
            .filter(|r| registry::is_history(&r.state))
            .count()
    }

    pub(super) fn discover(project: Project, history: bool) -> Self {
        let mut errors = Vec::new();
        let mut records = Vec::new();
        let store = project.dir.join(DEFAULT_STORE_DIR);
        let store_exists = match fs::symlink_metadata(&store) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Ok(meta) if meta.is_dir() => {
                let read = || {
                    let dir = PlatformRootedDir::open(&store)?;
                    checkpoint_store::upgrade::read_config(&store, &dir)?;
                    Registry::open(&store).list()
                };
                match read() {
                    Ok(listing) => {
                        if !listing.damaged.is_empty() {
                            errors.push(format!(
                                "{} unreadable workspace records",
                                listing.damaged.len()
                            ));
                        }
                        records = listing.records;
                    }
                    Err(e) => errors.push(e.message),
                }
                true
            }
            _ => {
                errors.push("the project store is inaccessible or is not a real directory".into());
                true
            }
        };
        let listed = if history {
            Vec::new()
        } else {
            protect::worktrees(&project).unwrap_or_else(|e| {
                errors.push(e.message);
                Vec::new()
            })
        };
        Self {
            project,
            store_exists,
            errors,
            records,
            listed,
        }
    }
}

fn ownership_changed() -> CliError {
    error(
        "cleanup/changed",
        "build or agent ownership changed. Review a new cleanup plan",
    )
}

impl Plan {
    // Don't publish a preview assembled across different ownership states.
    pub fn check_ownership_key(&self) -> Result<(), CliError> {
        if builds::ownership()?.1 != self.ownership_key {
            return Err(ownership_changed());
        }
        Ok(())
    }

    // Called with the checkout locked. Claim and session writers take the
    // same lock before publishing ownership. A release alone is no handoff.
    pub fn recheck_ownership(&self, tree: &Path) -> Result<(), CliError> {
        let (active, key) = builds::ownership()?;
        if key != self.ownership_key || active.iter().any(|owner| owner.matches(tree)) {
            return Err(ownership_changed());
        }
        Ok(())
    }

    pub fn incomplete(&self) -> bool {
        !self.unavailable.is_empty()
            || self.projects.iter().any(|p| !p.errors.is_empty())
            || self.rows.iter().any(Row::unknown)
    }

    /// Filter only history records. Keep errors visible, even if no
    /// receipt matches. A missing store must never look like empty history.
    pub fn filter_history(&mut self, query: &str) {
        let query = query.trim().to_lowercase();
        self.history_find = Some(query.clone());
        self.rows.retain(|r| {
            r.unknown()
                || [
                    Some(&r.path),
                    r.branch.as_ref(),
                    r.head.as_ref(),
                    r.checkpoint.as_ref(),
                    r.record.as_ref().map(|v| &v.workspace_id),
                ]
                .into_iter()
                .flatten()
                .any(|s| s.to_lowercase().contains(&query))
        });
    }

    pub fn blockers(&self) -> Vec<(&'static str, usize)> {
        let mut groups = std::collections::BTreeMap::new();
        for row in &self.rows {
            if row.selection.is_none() {
                let codes = row.reasons.iter().map(|r| r.code).collect::<BTreeSet<_>>();
                for code in codes {
                    *groups.entry(code).or_default() += 1;
                }
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        groups
    }
}

impl Row {
    fn new(project: usize, path: String, record: Option<Record>) -> Self {
        Self {
            signals: context::Signals::default(),
            project,
            path,
            branch: None,
            head: None,
            record,
            ownership: "unknown",
            reasons: Vec::new(),
            released: None,
            facts: None,
            idle: None,
            checkpoint: None,
            selection: None,
            held: 0,
            unreadable: None,
        }
    }

    fn block(&mut self, code: &'static str, message: impl Into<String>) {
        self.reasons.push(Reason {
            code,
            message: message.into(),
            unknown: false,
        });
    }

    pub(super) fn problem(&mut self, code: &'static str, message: impl Into<String>) {
        self.selection = None;
        self.reasons.push(Reason {
            code,
            message: message.into(),
            unknown: true,
        });
    }

    fn claimed(&self) -> bool {
        self.reasons.iter().any(|r| r.code == "cleanup/claimed")
    }

    pub fn unknown(&self) -> bool {
        self.reasons.iter().any(|r| r.unknown)
    }
    pub fn handoff(&self) -> bool {
        self.ownership != "managed" || self.released.is_none()
    }
    pub fn output_bytes(&self) -> u64 {
        self.facts.as_ref().map_or(0, |f| f.output_bytes)
    }
    pub fn archive_bytes(&self) -> u64 {
        self.facts
            .as_ref()
            .map_or(0, |f| f.binaries.iter().map(|b| b.allocated).sum())
    }
    pub fn allocated(&self) -> u64 {
        self.facts.as_ref().map_or(0, |f| f.allocated_bytes)
    }
    pub fn saved_at(&self) -> &str {
        self.record.as_ref().map_or("", |r| {
            r.reclaim
                .as_ref()
                .map_or(&r.last_seen_at, |q| q.started_at.as_str())
        })
    }

    pub fn verdict(&self) -> &'static str {
        if self.unknown() {
            return "cannot_tell";
        }
        if self
            .record
            .as_ref()
            .is_some_and(|r| r.state != registry::STATE_READY)
        {
            return "in_progress";
        }
        if self.selection.is_none() {
            return "keep";
        }
        if self.handoff() {
            "handoff_required"
        } else {
            "candidate"
        }
    }

    // Suggestions rank evidence. They never decide which trees may be selected.
    pub fn assessment(&self) -> &'static str {
        if self.claimed() {
            return "active";
        }
        let Some(f) = &self.facts else {
            return "unavailable";
        };
        if self.held > 0
            || f.in_progress.is_some()
            || self.reasons.iter().any(|r| {
                matches!(
                    r.code,
                    "stale/in-session" | "stale/recent-change" | "ws/worktree-locked"
                )
            })
        {
            "active"
        } else if f.staged
            || f.modified + f.untracked + f.ignored + f.untracked_excluded > 0
            || f.nested
            || f.unpushed.is_some_and(|n| n > 0)
            || f.custom && !f.excluded.is_empty()
        {
            "review_work"
        } else if !f.unknown.is_empty() || self.ownership == "unknown" {
            "unavailable"
        } else if f.merged == Some(true) || f.upstream_gone || self.released.is_some() {
            "likely_finished"
        } else {
            "review"
        }
    }

    /// An owner may want to review these together. No files are excluded,
    /// and the checked-out commit is already in the main checkout's history.
    pub fn merged_handoff(&self) -> bool {
        self.verdict() == "handoff_required"
            && self.assessment() == "likely_finished"
            && self.facts.as_ref().is_some_and(|f| {
                f.merged == Some(true) && f.unpushed == Some(0) && f.excluded.is_empty()
            })
            && !self.signals.pulls.iter().any(|(_, state)| state == "OPEN")
    }

    /// Only the owner can release a workspace. A clean-looking diff, age or
    /// remote branch never substitutes for that decision.
    pub fn recommended(&self) -> bool {
        self.verdict() == "candidate"
            && self.output_bytes() > 0
            && self.facts.as_ref().is_some_and(|f| f.tracked_stores == 0)
            && self.assessment() == "likely_finished"
            && !self.signals.pulls.iter().any(|(_, state)| state == "OPEN")
    }

    fn priority(&self) -> u8 {
        match self.verdict() {
            "candidate" => 0,
            "handoff_required" => 1,
            _ if self.assessment() == "active" => 4,
            _ if self.output_bytes() > 0 => 2,
            _ => 3,
        }
    }

    fn saved(&mut self, registry: &Registry) {
        let Some(r) = self.record.as_ref() else {
            return;
        };
        let reader = StoreReader::new(registry.store());
        let rescue = r.reclaim.as_ref().and_then(|q| q.rescue_checkpoint.clone());
        let id = rescue.or_else(|| {
            reader
                .heads
                .read(&r.workspace_id)
                .ok()?
                .as_object()?
                .get("checkpoint_id")?
                .as_str()
                .map(str::to_owned)
        });
        if let Some(id) = id {
            if RecordId::new(id.clone()).is_ok_and(|id| reader.records.read(&id).is_ok()) {
                self.checkpoint = Some(id);
                return;
            }
        } else if r.rescue_head.is_none()
            && matches!(reader.heads.exists(&r.workspace_id), Ok(false))
        {
            return;
        }
        self.problem(
            "cleanup/missing-save",
            "recorded checkpoint unavailable. Check the store with ckpt verify",
        );
    }

    fn inspect(
        &mut self,
        repo: &Repo,
        registry: &Registry,
        at: &protect::Listed,
        tree: &Path,
        opts: Options,
        report: bool,
    ) {
        if !repo.errors.is_empty() {
            self.problem("cleanup/store", "resolve the project errors before cleanup");
        }
        if let Some(r) = &self.record {
            if r.state != registry::STATE_READY {
                self.ownership = "registry";
                if let Err(e) = registry.refuse_unless_ours(r) {
                    self.problem(e.code, e.message);
                } else {
                    self.saved(registry);
                }
                return;
            }
        }
        let marked =
            match registry.cleanup_ownership(tree, &repo.project.common, self.record.as_ref()) {
                Ok(marker) => {
                    self.ownership = match (self.record.is_some(), marker) {
                        (_, true) => "managed",
                        (true, false) => "protected",
                        _ => "external",
                    };
                    self.saved(registry);
                    self.released = self
                        .record
                        .as_ref()
                        .and_then(|r| r.released_at.as_ref())
                        .map(|_| "explicit");
                    marker
                }
                Err(why) => {
                    self.problem("cleanup/identity", why);
                    false
                }
            };
        if at.locked.is_some() {
            self.block("ws/worktree-locked", "Git locked this worktree");
        }
        if at.prunable.is_some() {
            self.problem("cleanup/prunable", "unavailable Git registration");
        }
        if at.head.is_none() {
            self.problem("cleanup/no-head", "no Git commit was reported");
        }
        let facts = match if opts.recommend {
            inventory::inspect_recommended(&repo.project, tree)
        } else if opts.archive_output {
            inventory::inspect_archives(&repo.project, tree)
        } else {
            inventory::inspect_mode(&repo.project, tree, report)
        } {
            Ok(f) => f,
            Err(why) => {
                self.problem("cleanup/inspection", why);
                return;
            }
        };
        if at.head.as_deref() != Some(facts.observed_head.as_str()) {
            self.problem(
                "cleanup/head-changed",
                "Git HEAD changed during inspection. Scan again",
            );
        }
        for why in &facts.unknown {
            self.problem("cleanup/incomplete", why.clone());
        }
        if facts.excluded.iter().any(|e| e.source == "auto") {
            self.problem(
                "cleanup/incomplete",
                "an exclusion has no corresponding detected output root",
            );
        }
        if facts.untracked_excluded > 0 {
            self.block("ws/untracked-ignored", "an exclusion covers untracked files that Git does not ignore. Review the excluded directory first");
        }
        if opts.recommend && facts.binaries.is_empty() && facts.archive_review_required {
            self.block(
                "cleanup/archive-review-required",
                "installed dependencies or uncertain output. Review separately with --archive-output",
            );
        }
        if opts.archive_output && facts.binaries.is_empty() {
            self.block("cleanup/no-archive", "no eligible artifacts to archive");
        }
        if opts.output_only && facts.output_bytes == 0 {
            self.block("cleanup/no-output", "no measured build output to remove");
        }
        if facts.staged {
            self.block("ws/reclaim-staged", "preserve staged changes in Git first");
        }
        if facts.in_progress.is_some() {
            self.block("ws/vcs-in-progress", "finish the Git operation first");
        }
        if facts.nested {
            self.block(
                "cleanup/nested",
                format!(
                    "nested repository or checkpoint store at {:?} needs review",
                    facts.nested_path.as_deref().unwrap_or(".")
                ),
            );
        }
        if facts.custom && !facts.excluded.is_empty() && facts.binaries.is_empty() {
            self.block(
                "cleanup/exclusions",
                "custom rules exclude files. Review them before using workspace tools",
            );
        }
        match facts.unpushed {
            Some(0) => {}
            // Only an explicit verified-archive plan may leave local
            // commits in place while moving individual ignored artifacts.
            Some(_) if archive::keeps_commits(opts, &facts) => {}
            Some(_) => self.block(
                "ws/unpushed-commits",
                if facts.has_remote_refs {
                    "commits absent from remote-tracking refs"
                } else {
                    "no remote-tracking refs. Keep local commits"
                },
            ),
            None => self.problem(
                "ws/vcs-unknown",
                "cannot establish which commits are held remotely",
            ),
        }
        if let Some(r) = &self.record {
            if r.rescue_head.is_some() && r.policy_hash != facts.policy_hash {
                self.block(
                    "ws/policy-changed",
                    "exclusions changed since the last save. Review and save again",
                );
            }
        }
        let now = SystemTime::now();
        self.idle = facts
            .newest_change
            .and_then(|at| now.duration_since(at).ok());
        if let Some(r) = self
            .record
            .as_ref()
            .filter(|_| !self.unknown() && !self.claimed() && !facts.nested && marked)
        {
            let mut judged = stale::judge(registry, r, opts.idle, true, opts.sudo_scan, now);
            archive::check_reclaim(&mut judged, opts, &facts);
            if judged.ended_session.is_some() {
                self.released = Some("ended_session");
            }
            self.idle = judged.idle_for;
            if let Some(activity) = &judged.activity {
                self.held = activity.holders.len();
                self.unreadable = activity
                    .process_scan
                    .then_some(activity.unreadable_processes.len());
            }
            self.include(judged.reasons);
        } else {
            match self.idle {
                None => self.problem(
                    "cleanup/clock",
                    "cannot establish the time of the last change",
                ),
                Some(d) if d < opts.idle => {
                    self.block("stale/recent-change", "changed within the idle window")
                }
                _ => {}
            }
        }
        if !marked && self.record.as_ref().is_some_and(|r| r.session.is_some()) {
            self.block(
                "stale/in-session",
                "a session is recorded. Inspect with ckpt ws list",
            );
        }
        self.facts = Some(facts);
    }

    // Run privileged checks serially, only for processes the shared preview
    // could not inspect. The executor still gathers new evidence under lock.
    fn finish(
        &mut self,
        repo: &Repo,
        pending: &activity::Activity,
        opts: Options,
        ownership_key: &str,
    ) {
        if self.facts.is_none() || self.claimed() {
            return;
        }
        if self.ownership != "managed" {
            // A positive blocker needs no privileged follow-up. Still report
            // the number of unresolved processes in the evidence.
            let skip = opts.sudo_scan && (self.held > 0 || !self.reasons.is_empty());
            if opts.sudo_scan && !skip && self.unreadable.is_some_and(|n| n > 0) {
                let mut retry = pending.clone();
                if let Err(why) = activity::rescan_with_sudo(Path::new(&self.path), &mut retry) {
                    self.problem("stale/sudo-scan-failed", why);
                }
                self.held += retry.holders.len();
                self.unreadable = Some(retry.unreadable_processes.len());
            }
            if self.held > 0 {
                self.block("stale/in-use", "processes still hold the tree");
            }
            if !skip && self.unreadable != Some(0) {
                self.problem("stale/process-unreadable", "process inspection incomplete");
            }
        }
        if self.reasons.is_empty() {
            self.selection = self
                .facts
                .as_ref()
                .and_then(|f| self.id(repo, f, opts, ownership_key));
            if self.selection.is_none() {
                self.problem(
                    "cleanup/identity",
                    "cannot encode this workspace's identity",
                );
            } else if self.handoff() {
                self.block("cleanup/handoff-required", "requires handoff by the owner");
            }
        }
    }

    fn include(&mut self, reasons: Vec<stale::Reason>) {
        for r in reasons {
            if r.code != "stale/not-released"
                && !self
                    .reasons
                    .iter()
                    .any(|old| old.code == r.code && (!r.cannot_tell || old.unknown))
            {
                let message = match r.code {
                    "stale/process-unreadable" => "process inspection incomplete".into(),
                    "stale/in-use" => "processes still hold the tree".into(),
                    _ => r.message,
                };
                self.reasons.push(Reason {
                    code: r.code,
                    message,
                    unknown: r.cannot_tell,
                });
            }
        }
    }

    fn id(
        &self,
        repo: &Repo,
        facts: &inventory::Facts,
        opts: Options,
        ownership_key: &str,
    ) -> Option<String> {
        let record = self.record.as_ref().map_or(Value::Null, Record::to_json);
        let payload = Value::Array(vec![
            Value::from(repo.project.common.to_string_lossy().as_ref()),
            Value::from(self.path.as_str()),
            Value::from(facts.fingerprint.as_str()),
            Value::from(self.ownership),
            Value::from(ownership_key),
            Value::from(self.released.unwrap_or_default()),
            Value::from(opts.idle.as_secs().to_string()),
            Value::Bool(opts.sudo_scan),
            if opts.archive_output || (opts.recommend && !facts.binaries.is_empty()) {
                Value::from(archive::directory(&repo.project)?.to_str()?)
            } else {
                Value::Bool(opts.output_only)
            },
            record,
        ]);
        let hash = sha256_hex(&canonical_bytes(&payload).ok()?);
        Some(format!("tree-{}", &hash[..24]))
    }
}
