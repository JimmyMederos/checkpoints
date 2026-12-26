//! Join Git's live list with the registry. Paths locate possible records,
//! never establish workspace identity or consent.
use super::*;
use checkpoint_format::{canonical_bytes, sha256_hex, RecordId};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_history::StoreReader;
use checkpoint_workspace::activity;
use std::collections::HashMap;
use std::fs;

pub(super) struct Repo {
    pub project: Project,
    pub store_exists: bool,
    pub errors: Vec<String>,
    records: Vec<Record>,
    pub(super) listed: Vec<protect::Listed>,
}

#[derive(Default)]
pub(super) struct Plan {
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

impl Plan {
    pub fn incomplete(&self) -> bool {
        !self.unavailable.is_empty()
            || self.projects.iter().any(|p| !p.errors.is_empty())
            || self.rows.iter().any(Row::unknown)
    }

    pub fn scan(paths: &[String], opts: Options, history: bool) -> Result<Self, CliError> {
        let mut plan = Self::default();
        for (path, project) in crate::projects::roots(paths)? {
            match project {
                Ok(project) => plan.projects.push(Repo::discover(project, history)),
                Err(why) => plan.unavailable.push((path, why)),
            }
        }
        let listed_paths = plan
            .projects
            .iter()
            .flat_map(|repo| repo.listed.iter())
            .filter_map(|at| at.path.as_deref());
        let (counts, unreadable) = if opts.sudo_scan {
            (HashMap::new(), None)
        } else {
            activity::inventory_holders(listed_paths)
        };
        let mut directories = HashMap::<(u64, u64), usize>::new();
        for (n, repo) in plan.projects.iter().enumerate() {
            let registry = Registry::open(repo.project.dir.join(DEFAULT_STORE_DIR));
            let mut seen = BTreeSet::new();
            for at in &repo.listed {
                let mut row = Row::new(n, at.shown.clone(), None);
                row.head.clone_from(&at.head);
                row.branch.clone_from(&at.branch);
                if let Some(tree) = at.path.as_deref() {
                    row.path = tree.to_string_lossy().into_owned();
                    row.held = counts.get(tree).copied().unwrap_or_default();
                    row.unreadable = unreadable;
                    let mut records = repo
                        .records
                        .iter()
                        .filter(|r| !registry::is_history(&r.state) && Path::new(&r.path) == tree);
                    if let Some(r) = records.next() {
                        seen.insert(&r.workspace_id);
                        row.record = Some(r.clone());
                        if records.next().is_some() {
                            row.problem("cleanup/ambiguous", "several records claim this path");
                        }
                    }
                    row.inspect(repo, &registry, at, tree, opts);
                    if let Some(f) = &row.facts {
                        let key = (f.device, f.inode);
                        if let Some(first) = directories.get(&key) {
                            let original = &mut plan.rows[*first];
                            original.problem(
                                "cleanup/alias",
                                "this directory was listed more than once",
                            );
                            row.problem(
                                "cleanup/alias",
                                "directory already counted in another row",
                            );
                            row.facts = None;
                        } else {
                            directories.insert(key, plan.rows.len());
                        }
                    }
                } else {
                    row.problem(
                        "cleanup/path",
                        "worktree path cannot be represented as UTF-8",
                    );
                }
                plan.rows.push(row);
            }
            for r in &repo.records {
                if seen.contains(&r.workspace_id) {
                    continue;
                }
                if history {
                    if r.reclaim.is_none() && !registry::is_history(&r.state) {
                        continue;
                    }
                } else if registry::is_history(&r.state) {
                    continue;
                }
                let mut row = Row::new(n, r.path.clone(), Some(r.clone()));
                row.ownership = "registry";
                let git = r.reclaim.as_ref().and_then(|q| q.git.as_ref());
                row.branch = git
                    .and_then(|g| g.branch.clone())
                    .or_else(|| r.worktree.as_ref().and_then(|w| w.branch.clone()));
                row.head = git.and_then(|g| g.head.clone());
                if let Err(e) = registry.refuse_unless_ours(r) {
                    row.problem(e.code, e.message);
                } else {
                    row.saved(&registry);
                    if !history && r.state == registry::STATE_READY {
                        row.block(
                            "cleanup/registry-only",
                            "outside the linked worktree list. Inspect with ckpt ws list",
                        );
                    }
                }
                plan.rows.push(row);
            }
        }
        if history {
            plan.rows.sort_by(|a, b| b.saved_at().cmp(a.saved_at()));
        } else {
            plan.rows.sort_by_key(|r| {
                (
                    r.priority(),
                    std::cmp::Reverse(r.output_bytes()),
                    r.assessment() != "likely_finished",
                    std::cmp::Reverse(r.allocated()),
                )
            });
        }
        Ok(plan)
    }
}

impl Row {
    fn new(project: usize, path: String, record: Option<Record>) -> Self {
        Self {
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

    fn problem(&mut self, code: &'static str, message: impl Into<String>) {
        self.selection = None;
        self.reasons.push(Reason {
            code,
            message: message.into(),
            unknown: true,
        });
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
        let facts = match inventory::inspect(&repo.project, tree) {
            Ok(f) => f,
            Err(why) => {
                self.problem("cleanup/inspection", why);
                return;
            }
        };
        for why in &facts.unknown {
            self.problem("cleanup/incomplete", why.clone());
        }
        if facts.untracked_excluded > 0 {
            self.block("ws/untracked-ignored", "an exclusion covers untracked files that Git does not ignore. Review the excluded directory first");
        }
        if facts.staged {
            self.block("ws/reclaim-staged", "preserve staged changes in Git first");
        }
        if facts.in_progress.is_some() {
            self.block("ws/vcs-in-progress", "finish the Git operation first");
        }
        if facts.nested {
            self.block("cleanup/nested", "nested repository needs review");
        }
        if facts.custom && !facts.excluded.is_empty() {
            self.block(
                "cleanup/exclusions",
                "custom rules exclude files. Review them before using workspace tools",
            );
        }
        match facts.unpushed {
            Some(0) => {}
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
            .filter(|_| !self.unknown() && !facts.nested && marked)
        {
            let judged = stale::judge(registry, r, opts.idle, true, opts.sudo_scan, now);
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
        } else if opts.sudo_scan && !self.unknown() && !facts.nested {
            let (activity, reasons) = stale::activity_checks(registry, tree, opts.idle, true, now);
            self.held = activity.holders.len();
            self.unreadable = activity
                .process_scan
                .then_some(activity.unreadable_processes.len());
            self.include(reasons);
        } else {
            if self.held > 0 {
                self.block("stale/in-use", "processes still hold the tree");
            }
            if self.unreadable != Some(0) && !opts.sudo_scan {
                self.problem("stale/process-unreadable", "process inspection incomplete");
            }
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
        if self.reasons.is_empty() {
            self.selection = self.id(repo, &facts, opts);
            if self.selection.is_none() {
                self.problem(
                    "cleanup/identity",
                    "cannot encode this workspace's identity",
                );
            } else if self.handoff() {
                self.block("cleanup/handoff-required", "requires handoff by the owner");
            }
        }
        self.facts = Some(facts);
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

    fn id(&self, repo: &Repo, facts: &inventory::Facts, opts: Options) -> Option<String> {
        let record = self.record.as_ref().map_or(Value::Null, Record::to_json);
        let payload = Value::Array(vec![
            Value::from(repo.project.common.to_string_lossy().as_ref()),
            Value::from(self.path.as_str()),
            Value::from(facts.fingerprint.as_str()),
            Value::from(self.ownership),
            Value::from(self.released.unwrap_or_default()),
            Value::from(opts.idle.as_secs().to_string()),
            Value::Bool(opts.sudo_scan),
            record,
        ]);
        let hash = sha256_hex(&canonical_bytes(&payload).ok()?);
        Some(format!("tree-{}", &hash[..24]))
    }
}
