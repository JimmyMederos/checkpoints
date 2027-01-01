//! Observations for the next agent. No session end, workspace release,
//! file capture, build mutation or cleanup consent occurs here.
use super::*;

pub(super) fn current(s: &Session) -> bool {
    let path = Path::new(&s.checkout);
    projects::identity(path).ok().as_ref() == Some(&s.identity)
        && project(path).ok().as_ref() == Some(&s.project)
}

/// Only tag an already requested capture. A runner variable from a
/// different checkout must never attach work to this agent's handoff.
pub(crate) fn capture_session(root: &Path) -> Option<String> {
    let id = std::env::var(ENV).ok()?;
    let s = lookup(Some(&id)).ok()?;
    (s.is_active() && same_path(root, Path::new(&s.checkout)) && current(&s))
        .then(|| checkpoint_format::sha256_hex(id.as_bytes()))
}

fn workspace(s: &Session) -> Option<JsonObject> {
    let tree = Path::new(&s.checkout);
    let project = projects::registered_project(Path::new(&s.project)).ok()?;
    let (kind, record) = if same_path(&project.dir, tree) {
        ("primary", None)
    } else {
        let repo = plan::Repo::discover(project, true);
        if !repo.errors.is_empty() {
            return None;
        }
        let mut rows = repo
            .records
            .into_iter()
            .filter(|r| !registry::is_history(&r.state) && same_path(Path::new(&r.path), tree));
        let record = rows.next();
        if rows.next().is_some() {
            return None;
        }
        let marked = Registry::open(repo.project.dir.join(DEFAULT_STORE_DIR))
            .cleanup_ownership(tree, &repo.project.common, record.as_ref())
            .ok()?;
        let kind = if marked {
            "managed"
        } else if record.is_some() {
            "protected"
        } else {
            "external"
        };
        (kind, record)
    };
    Some(JsonObject::from([
        ("ownership", kind.into()),
        (
            "workspace_id",
            record
                .as_ref()
                .map_or(Value::Null, |r| r.workspace_id.as_str().into()),
        ),
        (
            "released_at",
            record
                .and_then(|r| r.released_at)
                .map_or(Value::Null, Value::from),
        ),
    ]))
}

fn reservation(s: &Session, catalog: &Catalog) -> &'static str {
    let Some(id) = &s.claim_id else {
        return "none";
    };
    let Some(claim) = catalog.claims.iter().find(|c| {
        &c.id == id
            && c.checkout_id.as_ref() == Some(&s.identity)
            && s.target
                .as_deref()
                .is_some_and(|path| same_path(Path::new(&c.path), Path::new(path)))
    }) else {
        return "unavailable";
    };
    if claim.released.is_some() {
        "released"
    } else {
        "held"
    }
}

struct Evidence {
    bound: bool,
    git: Option<Box<GitFacts>>,
    ownership: Option<JsonObject>,
    actions: Option<JsonObject>,
    claim: &'static str,
}

fn observe(s: &Session, paths_ok: bool) -> Result<Evidence, CliError> {
    let tree = Path::new(&s.checkout);
    let bound = paths_ok && current(s);
    let git = bound.then(|| inspect(tree)).flatten();
    let ownership = bound.then(|| workspace(s)).flatten();
    let actions = crate::action::for_session(tree, &s.id).ok();
    let bound = bound && current(s);
    // A new agent can start as soon as finish releases the account lock.
    // Never report that agent's checkout as this session's result.
    let catalog = Catalog::read()?;
    if !catalog.sessions.iter().any(|r| r.value() == s.value()) {
        return Err(error(
            "agent/changed",
            "session changed during handoff. Request a new handoff",
        ));
    }
    Ok(Evidence {
        bound,
        git: if bound { git } else { None },
        ownership: if bound { ownership } else { None },
        actions,
        claim: reservation(s, &catalog),
    })
}

fn action_summary(items: Option<&JsonObject>, reasons: &mut Vec<&'static str>) -> String {
    let Some(items) = items else {
        return "Action history unavailable.".into();
    };
    let pending = report::count(items, "pending");
    let linked = report::count(items, "linked");
    let before = report::count(items, "before_only");
    if pending > 0 {
        reasons.push("action_pending");
    }
    if before > 0 {
        reasons.push("before_only");
    }
    if linked == 0 {
        return "No explicit actions linked. The session itself saves no files.".into();
    }
    let latest = items
        .get("recent")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(Value::as_object)
        .map(|row| report::field(row, "id"))
        .filter(|id| id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|id| format!("  ·  latest {id}"))
        .unwrap_or_default();
    format!("Explicit actions {linked}{latest}  ·  pending {pending}  ·  before only {before}  ·  counts alone cannot confirm file coverage")
}

impl Evidence {
    // Advisory only. Git status misses ignored files, and the account can
    // change again before the next operation. Never issue a selection here.
    fn append(
        self,
        s: &Session,
        doc: &mut JsonObject,
        lines: &mut Vec<String>,
        file_unknown: bool,
    ) -> bool {
        let git = self.git.as_deref();
        let incomplete = file_unknown
            || !self.bound
            || git.is_none_or(|g| g.unpushed.is_none())
            || self.ownership.is_none()
            || self.actions.is_none()
            || self.claim == "unavailable";
        let owner = self
            .ownership
            .as_ref()
            .map_or("unknown", |o| report::field(o, "ownership"));
        let moved = s
            .head
            .as_ref()
            .zip(git.and_then(|g| g.head.as_ref()))
            .map(|(a, b)| a != b);
        let mut reasons = Vec::new();
        if s.is_active() {
            reasons.push("session_active");
        }
        if self.claim == "held" {
            reasons.push("build_held");
        }
        if let Some(g) = git {
            for (observed, reason) in [
                (g.modified != 0, "modified"),
                (g.untracked != 0, "untracked"),
                (!g.hidden.is_empty(), "hidden_tracked"),
                (g.in_progress.is_some(), "git_in_progress"),
                (g.unpushed.is_some_and(|n| n > 0), "local_commits"),
            ] {
                if observed {
                    reasons.push(reason);
                }
            }
        }
        lines.push(action_summary(self.actions.as_ref(), &mut reasons));
        let (state, advice) = if incomplete {
            (
                "unknown",
                "Incomplete evidence. Inspect the checkout, reservations and action history.",
            )
        } else if s.is_active() || self.claim == "held" {
            (
                "active",
                "Leave this checkout in place until its owner finishes.",
            )
        } else if owner == "primary" {
            ("primary", "The primary checkout stays in place.")
        } else if !reasons.is_empty() {
            (
                "preserve",
                "Review outstanding work and preserve wanted files first.",
            )
        } else {
            (
                "review",
                "Check ignored files and ownership in a fresh cleanup plan.",
            )
        };
        if moved == Some(true) {
            lines.push("HEAD differs from the starting commit.".into());
        }
        lines.push(format!(
            "Workspace {owner}  ·  build claim {}  ·  {advice}",
            self.claim
        ));
        doc.set(
            "cleanup_review",
            JsonObject::from([
                ("state", state.into()),
                (
                    "outstanding",
                    Value::Array(reasons.into_iter().map(Value::from).collect()),
                ),
                ("head_changed", moved.map_or(Value::Null, Value::from)),
            ])
            .into(),
        );
        doc.set("checkout_current", self.bound.into());
        doc.set("workspace", self.ownership.map_or(Value::Null, Value::from));
        doc.set("build_claim", self.claim.into());
        let capture = match &self.actions {
            None => "unknown",
            Some(a) if report::count(a, "linked") == 0 => "unrecorded",
            Some(a) if report::count(a, "pending") > 0 => "pending",
            Some(a) if report::count(a, "before_only") > 0 => "before_only",
            Some(_) => "recorded",
        };
        doc.set("session_saves_files", false.into());
        doc.set("action_capture", capture.into());
        doc.set("actions", self.actions.map_or(Value::Null, Value::from));
        doc.set("incomplete", incomplete.into());
        incomplete
    }
}

// A completed job already has its exit status. A failed read, a busy
// vault or an intervening owner cannot turn success into a failed command.
fn best_effort(s: &Session, paths_ok: bool) -> Evidence {
    observe(s, paths_ok).unwrap_or(Evidence {
        bound: false,
        git: None,
        ownership: None,
        actions: None,
        claim: "unavailable",
    })
}

pub(super) fn terminal(s: &Session, paths_ok: bool, code: i32) {
    let seen = best_effort(s, paths_ok);
    let mut lines = Vec::new();
    git_report(seen.git.as_deref(), &mut lines);
    seen.append(s, &mut JsonObject::new(), &mut lines, false);
    crate::emit::diagnostic(format_args!(
        "ckpt  ·  exit {code}  ·  {}",
        lines.join("\n")
    ));
}

pub(super) fn completion(
    s: &Session,
    paths_ok: bool,
    doc: &mut JsonObject,
    lines: &mut Vec<String>,
) {
    let seen = best_effort(s, paths_ok);
    report(doc, lines, s, seen.git.as_deref(), false);
    seen.append(s, doc, lines, false);
}

// A linked receipt counts as evidence of a save, never proof that it
// contains a particular file. Read contents only on an explicit query.
fn file_coverage(
    s: &Session,
    actions: Option<&JsonObject>,
    path: &str,
    lines: &mut Vec<String>,
) -> (JsonObject, bool) {
    let latest = actions
        .and_then(|a| a.get("recent"))
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(Value::as_object);
    let mut result = latest
        .and_then(|a| {
            find::before_file(
                &s.checkout,
                report::field(a, "id"),
                report::field(a, "before"),
                path,
            )
            .ok()
        })
        .unwrap_or_else(|| {
            let unrecorded = actions.is_some_and(|a| report::count(a, "linked") == 0);
            JsonObject::from([
                ("path", path.into()),
                (
                    "state",
                    if unrecorded { "unrecorded" } else { "unknown" }.into(),
                ),
            ])
        });
    let state = report::field(&result, "state");
    let unavailable = state == "unknown";
    let advice = match state {
        "unrecorded" => "No action recorded for this session. Check other saves with ckpt find.",
        "verified" => "Verified regular file in the latest linked action's before save.",
        "excluded" => "Excluded under the latest linked action's before-save rules.",
        "absent" => {
            "Absent from the latest linked action's before save. Check older saves with ckpt find."
        }
        "directory" => "The before save has entries under this directory. Name one file to verify it.",
        "link" => "The path or an ancestor was a link in the before save. Use action recover to inspect it.",
        _ => "Could not verify the latest linked before save. Inspect action history.",
    };
    lines.push(format!("{path:?}  ·  {advice}"));
    if let Some(token) = result
        .get("pick")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        command(
            &mut result,
            lines,
            "preview_argv",
            &[
                &executable(),
                "find",
                path,
                "--root",
                &s.checkout,
                "--pick",
                &token,
            ],
        );
        lines.push("Add --into NEW_DIR to copy only this file.".into());
    }
    (result, unavailable)
}

pub(super) fn show(p: &ParsedArgs, out: &mut impl Write, s: &Session) -> Result<i32, CliError> {
    let seen = observe(s, true)?;
    let bound = seen.bound;
    let mut lines = vec![format!(
        "Agent handoff  ·  {}  ·  {:?}",
        s.state(),
        s.checkout
    )];
    let mut doc = JsonObject::from([
        ("schema", 1.into()),
        ("action", "handoff".into()),
        ("session", s.summary()),
        ("git", git_report(seen.git.as_deref(), &mut lines)),
    ]);
    let file_unknown = p.flag("path").is_some_and(|path| {
        let (file, unknown) = file_coverage(s, seen.actions.as_ref(), path, &mut lines);
        doc.set("file_coverage", file.into());
        unknown
    });
    let incomplete = seen.append(s, &mut doc, &mut lines, file_unknown);
    lines.push("Session completion never authorizes cleanup. Check the owner and preserve local work first.".into());
    let bin = executable();
    command(
        &mut doc,
        &mut lines,
        "history_argv",
        &[&bin, "action", "history", "--root", &s.checkout, "--json"],
    );
    if bound {
        command(
            &mut doc,
            &mut lines,
            "plan_argv",
            &[&bin, "cleanup", "plan", &s.project, "--json"],
        );
    }
    emit(p, &doc.into(), &lines, out)?;
    Ok(if incomplete { 3 } else { 0 })
}
