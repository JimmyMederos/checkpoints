//! A session and its optional build claim live in the same private catalog.
//! The ID follows one holder, never the next holder of a reused path.
use super::builds::Catalog;
use super::view::{command, number, text};
use super::*;
use crate::projects;
use checkpoint_fs::ntfs::{path_within, real_path, same_path};
use checkpoint_fs::PlatformRootedDir;
use checkpoint_workspace::git::{self, GitFacts, Vcs};
use std::io::Read;

mod handoff;
mod runner;
pub(crate) use handoff::capture_session;

const GUIDE: &str = include_str!("../../../../skills/checkpoints/SKILL.md");
const ENV: &str = "CKPT_AGENT_SESSION";
const KEEP_FINISHED: usize = 256;

#[derive(Clone)]
pub(super) struct Session {
    id: String,
    pub(super) runner: bool,
    source: String,
    agent: String,
    task: String,
    project: String,
    pub checkout: String,
    pub identity: String,
    pub target: Option<String>,
    pub claim_id: Option<String>,
    head: Option<String>,
    started_at: String,
    finished_at: Option<String>,
}

impl Session {
    pub(super) fn managed(&self) -> bool {
        matches!(self.source.as_str(), "allocated" | "reused")
    }

    pub(super) fn is_active(&self) -> bool {
        self.finished_at.is_none()
    }

    fn state(&self) -> &'static str {
        if self.is_active() {
            "active"
        } else {
            "finished"
        }
    }

    fn fields(&self) -> JsonObject {
        JsonObject::from([
            ("agent", self.agent.as_str().into()),
            ("runner", self.runner.into()),
            ("target_source", self.source.as_str().into()),
            ("checkout", self.checkout.as_str().into()),
            ("project", self.project.as_str().into()),
            ("target", text(&self.target)),
            ("started_at", self.started_at.as_str().into()),
            ("finished_at", text(&self.finished_at)),
            ("state", self.state().into()),
            ("head", text(&self.head)),
        ])
    }

    /// Discovery reports can be cached, shared and consulted by other agents.
    pub(super) fn summary(&self) -> Value {
        self.fields().into()
    }

    fn detail(&self) -> JsonObject {
        let mut o = self.fields();
        o.set("session_id", self.id.as_str().into());
        o.set("task", self.task.as_str().into());
        o.set("claim_id", text(&self.claim_id));
        o
    }

    pub(super) fn value(&self) -> Value {
        let mut o = self.detail();
        o.set("identity", self.identity.as_str().into());
        o.into()
    }

    fn line(&self) -> String {
        format!(
            "{}  {}  {:?}  {:?}  {:?}",
            self.state(),
            self.id,
            self.agent,
            self.checkout,
            self.task
        )
    }
}

fn printable(s: &str, limit: usize) -> bool {
    !s.trim().is_empty()
        && s.len() <= limit
        && !s
            .chars()
            .any(|c| c == '\n' || crate::render::is_hidden_or_control(c))
}

/// Reject inconsistent records before any edit can drop an active veto.
pub(super) fn decode(doc: &JsonObject, claims: &[builds::Claim]) -> Option<Vec<Session>> {
    let active = claims
        .iter()
        .filter(|c| c.released.is_none())
        .map(|c| (c.id.as_str(), c))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    let mut held = BTreeSet::new();
    let mut rows = Vec::new();
    for row in doc.get("sessions")?.as_array()? {
        let o = row.as_object()?;
        let field = |k| {
            o.get(k)?
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let optional = |k| {
            if o.get(k)?.is_null() {
                Some(None)
            } else {
                field(k).map(Some)
            }
        };
        let target = optional("target")?;
        let source = match o.get("target_source") {
            Some(_) => field("target_source")?,
            None if doc.get("schema")?.as_int()? == 2 => {
                if target.is_some() { "explicit" } else { "none" }.into()
            }
            _ => return None,
        };
        let runner = match o.get("runner") {
            Some(v) => v.as_bool()?,
            None if doc.get("schema")?.as_int()? == 2 => false,
            _ => return None,
        };
        if !matches!(
            (source.as_str(), target.is_some()),
            ("none" | "unregistered", false)
                | (
                    "explicit"
                        | "CARGO_TARGET_DIR"
                        | "CARGO_BUILD_TARGET_DIR"
                        | "allocated"
                        | "reused",
                    true
                )
        ) {
            return None;
        }
        let s = Session {
            runner,
            source,
            id: field("session_id")?,
            agent: field("agent")?,
            task: field("task")?,
            checkout: field("checkout")?,
            identity: field("identity")?,
            project: field("project")?,
            head: optional("head")?,
            target,
            claim_id: optional("claim_id")?,
            started_at: field("started_at")?,
            finished_at: optional("finished_at")?,
        };
        if (s.managed() && doc.get("schema")?.as_int()? != 4)
            || !s.id.strip_prefix("agent-").is_some_and(|token| {
                token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit())
            })
            || !ids.insert(s.id.clone())
            || !paths.insert(s.checkout.clone())
            || !Path::new(&s.checkout).is_absolute()
            || !Path::new(&s.project).is_absolute()
            || !printable(&s.agent, 128)
            || !printable(&s.task, 512)
            || o.get("state")?.as_str()? != s.state()
            || s.target.is_some() != s.claim_id.is_some()
            || (s.is_active() && !held.insert(s.identity.clone()))
        {
            return None;
        }
        if let (Some(target), Some(id)) = (&s.target, &s.claim_id) {
            if !Path::new(target).is_absolute() {
                return None;
            }
            // A finished claim can have been replaced by a later user.
            if s.is_active() {
                let claim = active.get(id.as_str())?;
                if !same_path(Path::new(&claim.path), Path::new(target))
                    || !same_path(Path::new(&claim.checkout), Path::new(&s.checkout))
                    || claim.checkout_id.as_ref() != Some(&s.identity)
                    || claim.agent != s.agent
                    || claim.source != s.source
                {
                    return None;
                }
            }
        }
        rows.push(s);
    }
    Some(rows)
}

fn usage() -> CliError {
    error(
        "cli/usage",
        "see ckpt agent --help for commands and session IDs",
    )
}

fn checkout_error() -> CliError {
    error(
        "agent/checkout",
        "use a registered Git checkout or one of its linked worktrees",
    )
}

fn checkout(path: Option<&str>) -> Result<String, CliError> {
    let dir = std::path::absolute(path.unwrap_or("."))?;
    if real_path(&dir)? != dir {
        return Err(error(
            "agent/path",
            "use the checkout's real path without symlinks or .. components",
        ));
    }
    protect::top(&dir)
        .and_then(|p| p.into_os_string().into_string().ok())
        .ok_or_else(checkout_error)
}

fn project(tree: &Path) -> Result<String, CliError> {
    let (common, linked) = protect::repository(tree)?.ok_or_else(checkout_error)?;
    let repo = projects::registered_project(common.parent().ok_or_else(checkout_error)?)?;
    if !same_path(&repo.common, &common) || protect::top(tree).as_deref() != Some(tree) {
        return Err(checkout_error());
    }
    let listed = if linked {
        protect::worktrees(&repo)?
            .iter()
            .any(|w| w.path.as_deref() == Some(tree) && w.prunable.is_none())
    } else {
        same_path(tree, &repo.dir)
    };
    if !listed {
        return Err(checkout_error());
    }
    repo.dir
        .into_os_string()
        .into_string()
        .map_err(|_| checkout_error())
}

fn inspect(tree: &Path) -> Option<Box<GitFacts>> {
    match git::probe(tree, &|_| false) {
        Vcs::Git(f) if same_path(Path::new(&f.toplevel), tree) => Some(f),
        _ => None,
    }
}

struct Started {
    session: Session,
    previous: Option<Session>,
    claim: Option<builds::Claim>,
    previous_claim: Option<builds::Claim>,
    facts: Option<Box<GitFacts>>,
    cwd: std::path::PathBuf,
    cwd_id: String,
    registered: bool,
    lease: Option<runner::Lease>,
}

fn start(parsed: &ParsedArgs, path: Option<&str>, wrapped: bool) -> Result<Started, CliError> {
    let task = parsed
        .flag("task")
        .or(wrapped.then_some("Wrapped command"))
        .filter(|s| printable(s, 512))
        .ok_or_else(|| {
            error(
                "cli/usage",
                "give --task a printable description up to 512 bytes",
            )
        })?;
    let agent = parsed.flag("agent").unwrap_or("agent");
    if !printable(agent, 128) {
        return Err(error(
            "cli/usage",
            "give --agent a printable label up to 128 bytes",
        ));
    }
    let cwd = std::path::absolute(path.unwrap_or("."))?;
    let checkout = checkout(path)?;
    let cwd_id = projects::identity(&cwd).map_err(|why| error("agent/changed", why))?;
    let tree = Path::new(&checkout);
    if projects::state_dir().is_some_and(|state| path_within(&state, tree)) {
        return Err(error(
            "agent/path",
            "keep private Checkpoints state outside the checkout",
        ));
    }
    let held = PlatformRootedDir::open(tree)?;
    let _lock = super::lock_tree(tree)?;
    held.assert_path_binding(tree)?;
    let identity = projects::identity(tree).map_err(|why| error("agent/changed", why))?;
    let registered = parsed.flag_bool("register") && projects::register_checkout(&checkout)?;
    let main = project(tree)?;
    // Keep Git status (potentially slow) outside the account-wide lock.
    let facts = inspect(tree);
    let mut allocation = builds::allocation::Plan::prepare(parsed, &main, tree, &identity)?;
    let verified = if allocation.is_none() && parsed.flag("target").is_none() {
        builds::automatic::verified_release(&cwd, &identity)
    } else {
        None
    };
    let mut nonce = [0; 16];
    // waits: Linux-only session IDs use a kernel nonce.
    std::fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let id = format!("agent-{:032x}", u128::from_le_bytes(nonce));
    let lease = wrapped.then(|| runner::Lease::new(&id)).transpose()?;
    let result = Catalog::edit(|state| {
        if state.sessions.iter().any(|s| {
            s.is_active() && (s.identity == identity || same_path(Path::new(&s.checkout), tree))
        }) {
            return Err(error(
                "agent/busy",
                "this checkout already has a session. Inspect it with ckpt agent list",
            ));
        }
        if project(tree)? != main {
            return Err(checkout_error());
        }
        let (source, claim, previous_claim) = if let Some(plan) = &mut allocation {
            let (c, old) = plan.claim(state, &main, &checkout, agent)?;
            (c.source.clone(), Some(c), old)
        } else {
            let detected = match parsed.flag("target") {
                Some(target) => builds::automatic::Detection {
                    target: Some(target.to_owned()),
                    status: "explicit",
                },
                None => builds::automatic::detect(state, &cwd)?,
            };
            if let Some(target) = detected.target {
                let (c, old) = builds::claim_in(
                    state,
                    &checkout,
                    &target,
                    agent,
                    detected.status,
                    verified.as_deref(),
                )?;
                (c.source.clone(), Some(c), old)
            } else {
                (detected.status.to_owned(), None, None)
            }
        };
        held.assert_path_binding(tree)?;
        if claim
            .as_ref()
            .is_some_and(|c| c.checkout_id.as_ref() != Some(&identity))
        {
            return Err(checkout_error());
        }
        let s = Session {
            id,
            runner: wrapped,
            source,
            checkout: checkout.clone(),
            project: main,
            identity,
            agent: agent.into(),
            task: task.into(),
            target: claim.as_ref().map(|c| c.path.clone()),
            claim_id: claim.as_ref().map(|c| c.id.clone()),
            started_at: stamp(SystemTime::now()),
            head: facts.as_ref().and_then(|f| f.head.clone()),
            finished_at: None,
        };
        let previous = state
            .sessions
            .iter()
            .position(|old| same_path(Path::new(&old.checkout), tree))
            .map(|i| state.sessions.remove(i));
        state.sessions.push(s.clone());
        Ok(Started {
            session: s,
            previous,
            claim,
            previous_claim,
            cwd,
            cwd_id,
            registered,
            lease,
            facts,
        })
    });
    if result.is_ok() {
        if let Some(plan) = &mut allocation {
            plan.commit();
        }
    }
    result
}

pub(crate) fn needs_prompt(p: &ParsedArgs) -> bool {
    p.command == "agent"
        && p.positional.as_slice() == ["finish"]
        && !p.flag_bool("json")
        && std::env::var_os(ENV).is_none()
}

fn unknown() -> CliError {
    error(
        "agent/unknown",
        "no matching session. Check ckpt agent list",
    )
}

fn lookup(id: Option<&str>) -> Result<Session, CliError> {
    let state = Catalog::read()?;
    if let Some(id) = id {
        return state
            .sessions
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(unknown);
    }
    let current = checkout(None)?;
    let identity =
        projects::identity(Path::new(&current)).map_err(|why| error("agent/changed", why))?;
    state
        .sessions
        .into_iter()
        .find(|s| s.identity == identity && same_path(Path::new(&s.checkout), Path::new(&current)))
        .ok_or_else(unknown)
}

fn finish(id: &str, lease: Option<&runner::Lease>) -> Result<Session, CliError> {
    Catalog::edit(|state| {
        // Re-select by exact ID after a prompt or another process's edit.
        let i = state
            .sessions
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(unknown)?;
        if !state.sessions[i].is_active() {
            return Ok(state.sessions[i].clone());
        }
        if state.sessions[i].runner && lease.is_none() {
            runner::ensure_stopped(id)?;
        }
        let mut session = state.sessions.remove(i);
        if let Some(claim) = &session.claim_id {
            builds::release_in(state, claim)?;
        }
        session.finished_at = Some(stamp(SystemTime::now()));
        state.sessions.push(session.clone());
        // Ordered by completion, independent of wall-clock changes.
        if state.sessions.iter().filter(|s| !s.is_active()).count() > KEEP_FINISHED {
            if let Some(i) = state.sessions.iter().position(|s| !s.is_active()) {
                state.sessions.remove(i);
            }
        }
        Ok(session)
    })
}

fn git_report(facts: Option<&GitFacts>, lines: &mut Vec<String>) -> Value {
    let Some(f) = facts else {
        lines.push("Git status unavailable. Verify the checkout before any handoff.".into());
        return Value::Null;
    };
    lines.push(format!(
        "Git  ·  modified {}  ·  untracked {}  ·  hidden {}  ·  local commits {}",
        f.modified,
        f.untracked,
        f.hidden.len(),
        f.unpushed
            .map_or_else(|| "unknown".to_string(), |n| n.to_string())
    ));
    if let Some(op) = f.in_progress {
        lines.push(format!("Git {op} in progress"));
    }
    JsonObject::from([
        ("head", text(&f.head)),
        ("branch", text(&f.branch)),
        ("modified", number(f.modified)),
        ("untracked", number(f.untracked)),
        ("hidden", number(f.hidden.len() as u64)),
        ("unpushed", f.unpushed.map_or(Value::Null, number)),
        (
            "in_progress",
            f.in_progress.map_or(Value::Null, Value::from),
        ),
    ])
    .into()
}

// An extracted binary need not be on PATH. Resolve it in the CLI, never
// from a checkout or an untrusted field in a session.
fn executable() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or_else(|| "ckpt".to_owned())
}

fn report(
    doc: &mut JsonObject,
    lines: &mut Vec<String>,
    s: &Session,
    facts: Option<&GitFacts>,
    started: bool,
) {
    lines.push(s.line());
    doc.set("session", s.detail().into());
    doc.set("target_source", s.source.as_str().into());
    doc.set("git", git_report(facts, lines));
    if let Some(target) = &s.target {
        lines.push(format!("Build target {target:?} ({})", s.source));
    } else if s.source == "unregistered" {
        lines.push("External Cargo target outside approved parents. No build reservation.".into());
    }
    if started {
        let mut env = JsonObject::from([(ENV, s.id.as_str().into())]);
        if let Ok(exe) = std::env::current_exe() {
            if let Some(path) = exe.to_str() {
                env.set("CKPT_AGENT_BIN", path.into());
            }
        }
        if let Some(target) = &s.target {
            env.set("CARGO_TARGET_DIR", target.as_str().into());
        }
        doc.set("env", env.into());
    }
    let supervised = s.runner && s.is_active() && !matches!(runner::running(&s.id), Ok(false));
    doc.set("runner_active", supervised.into());
    let advice = if supervised {
        "The runner owns this session. It will check for background jobs and finish on exit."
    } else if s.is_active() {
        "Review changes, ignored files and local commits. Preserve wanted work and stop builds before finishing."
    } else {
        "Session finished. Files, Git branches and workspace release state are untouched. Review remaining work before cleanup."
    };
    doc.set("advice", advice.into());
    lines.push(advice.into());
    if facts.is_some() {
        command(
            doc,
            lines,
            "review_argv",
            &[
                "git",
                "--no-optional-locks",
                "-C",
                &s.checkout,
                "status",
                "--short",
                "--branch",
                "--ignored",
            ],
        );
    }
    let bin = executable();
    command(
        doc,
        lines,
        "handoff_argv",
        &[&bin, "agent", "handoff", &s.id, "--json"],
    );
    if s.is_active() {
        lines.push("The session reserves this checkout without saving files. Review action exclusions before recording.".into());
        doc.set("session_saves_files", false.into());
    }
    if s.is_active() && facts.is_some() {
        command(
            doc,
            lines,
            "capture_preview_argv",
            &[&bin, "action", "preview", "--root", &s.checkout, "--json"],
        );
    }
    if supervised {
        return;
    }
    if s.is_active() {
        if started {
            command(
                doc,
                lines,
                "status_argv",
                &[&bin, "agent", "status", &s.id, "--json"],
            );
        }
        command(
            doc,
            lines,
            "finish_argv",
            &[&bin, "agent", "finish", &s.id, "--json"],
        );
    } else if facts.is_some() {
        command(
            doc,
            lines,
            "plan_argv",
            &[&bin, "cleanup", "plan", &s.project, "--json"],
        );
    }
}

pub(crate) fn run(parsed: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    // A bare invocation teaches the workflow, even outside Git and
    // before there is any account state. It never starts a session.
    if parsed.positional.is_empty()
        && parsed.rest.is_empty()
        && parsed.flags.iter().all(|(k, _)| k == "json")
    {
        let doc = JsonObject::from([
            ("schema", 1.into()),
            ("action", "guide".into()),
            ("executable", executable().into()),
            ("instructions", GUIDE.into()),
        ]);
        emit(parsed, &doc.into(), &[GUIDE.trim_end().to_owned()], out)?;
        return Ok(0);
    }
    let (cmd, args) = parsed.positional.split_first().ok_or_else(usage)?;
    let wrapped = cmd == "run";
    if wrapped == parsed.rest.is_empty()
        || parsed.rest.first().is_some_and(String::is_empty)
        || args.len() > 1
        || (parsed.flag_bool("allocate")
            && (parsed.flag_bool("no-allocate") || parsed.flag("target").is_some()))
        || parsed.flags.iter().any(|(k, _)| {
            k != "json"
                && !(wrapped && k == "record")
                && !(cmd == "handoff" && k == "path")
                && (!matches!(cmd.as_str(), "start" | "run")
                    || !matches!(
                        k.as_str(),
                        "task" | "target" | "agent" | "register" | "allocate" | "no-allocate"
                    ))
        })
    {
        return Err(usage());
    }
    if parsed.flag("path").is_some_and(|path| {
        path.len() > 4096
            || path.starts_with("--")
            || checkpoint_fs::validate_rel_path(path).is_err()
    }) {
        return Err(usage());
    }
    let mut doc = JsonObject::from([("schema", 1.into()), ("action", cmd.as_str().into())]);
    let mut lines = Vec::new();
    let arg = args.first().map(String::as_str);
    match cmd.as_str() {
        "list" if arg.is_none() => {
            let state = Catalog::read()?;
            lines.push(format!("Agent sessions  ·  {}", state.sessions.len()));
            lines.extend(state.sessions.iter().map(Session::line));
            doc.set(
                "sessions",
                Value::Array(state.sessions.iter().map(|s| s.detail().into()).collect()),
            );
        }
        "run" | "start" => {
            let job = start(parsed, arg, wrapped)?;
            doc.set("registered", job.registered.into());
            if wrapped {
                return runner::run(parsed, out, job, doc);
            }
            report(
                &mut doc,
                &mut lines,
                &job.session,
                job.facts.as_deref(),
                true,
            );
        }
        "finish" | "status" | "handoff" => {
            // Never let a stale or malformed environment ID fall back to a
            // different owner in the current directory.
            let env = std::env::var_os(ENV);
            let id = match (arg, &env) {
                (None, Some(raw)) => Some(raw.to_str().ok_or_else(unknown)?),
                _ => arg,
            };
            if cmd == "finish" && id.is_none() && !needs_prompt(parsed) {
                return Err(error(
                    "cli/usage",
                    "provide a session ID or set CKPT_AGENT_SESSION",
                ));
            }
            let mut s = lookup(id)?;
            if cmd == "handoff" {
                return handoff::show(parsed, out, &s);
            }
            let current_facts = |s: &Session| {
                handoff::current(s)
                    .then(|| inspect(Path::new(&s.checkout)))
                    .flatten()
            };
            if cmd == "finish" && s.is_active() {
                if needs_prompt(parsed) {
                    let facts = current_facts(&s);
                    writeln!(out, "{}", s.line())?;
                    let mut review = Vec::new();
                    git_report(facts.as_deref(), &mut review);
                    for line in review {
                        writeln!(out, "{line}")?;
                    }
                    if let Some(target) = &s.target {
                        writeln!(out, "This will also release {target:?}.")?;
                    }
                    writeln!(out, "Preserve wanted work and stop builds first.")?;
                    write!(out, "Type finish to end this session > ")?;
                    out.flush()?;
                    let mut answer = String::new();
                    std::io::stdin().read_line(&mut answer)?;
                    if answer.trim() != "finish" {
                        return Err(error("agent/cancelled", "session left active"));
                    }
                }
                s = finish(&s.id, None)?;
            }
            if cmd == "finish" {
                handoff::completion(&s, true, &mut doc, &mut lines);
            } else {
                report(
                    &mut doc,
                    &mut lines,
                    &s,
                    current_facts(&s).as_deref(),
                    false,
                );
            }
        }
        _ => return Err(usage()),
    }
    emit(parsed, &doc.into(), &lines, out)?;
    Ok(0)
}
