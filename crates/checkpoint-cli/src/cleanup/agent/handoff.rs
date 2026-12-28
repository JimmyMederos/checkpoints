//! Observations for the next agent. No session end, workspace release,
//! file capture, build mutation or cleanup consent occurs here.
use super::*;

fn current(s: &Session) -> bool {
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

pub(super) fn show(p: &ParsedArgs, out: &mut impl Write, s: &Session) -> Result<i32, CliError> {
    let tree = Path::new(&s.checkout);
    let bound = current(s);
    let git = bound.then(|| inspect(tree)).flatten();
    let ownership = bound.then(|| workspace(s)).flatten();
    let actions = crate::action::for_session(tree, &s.id).ok();
    // Don't combine a stale session with a new owner's reservation.
    let catalog = Catalog::read()?;
    if !catalog.sessions.iter().any(|r| r.value() == s.value()) {
        return Err(error(
            "agent/changed",
            "session changed during handoff. Request a new handoff",
        ));
    }
    let bound = bound && current(s);
    let claim = reservation(s, &catalog);
    let incomplete = !bound
        || git.is_none()
        || ownership.is_none()
        || actions.is_none()
        || claim == "unavailable";
    let mut lines = vec![format!(
        "Agent handoff  ·  {}  ·  {:?}  ·  build claim {claim}",
        s.state(),
        s.checkout
    )];
    if incomplete {
        lines.push("INCOMPLETE  ·  check unavailable evidence before continuing.".into());
    }
    if bound {
        if let Some(o) = &ownership {
            lines.push(format!("Workspace  ·  {}", report::field(o, "ownership")));
        }
    }
    if let Some(items) = &actions {
        lines.push(format!(
            "Linked actions {}  ·  includes only explicitly recorded actions",
            report::count(items, "linked")
        ));
    }
    lines.push("Session completion never authorizes cleanup. Check the owner and preserve local work first.".into());
    let mut doc = JsonObject::from([
        ("schema", 1.into()),
        ("action", "handoff".into()),
        ("session", s.summary()),
        ("checkout_current", bound.into()),
        (
            "workspace",
            if bound {
                ownership.map_or(Value::Null, Value::from)
            } else {
                Value::Null
            },
        ),
        (
            "git",
            git_report(if bound { git.as_deref() } else { None }, &mut lines),
        ),
        ("build_claim", claim.into()),
        ("actions", actions.map_or(Value::Null, Value::from)),
        ("incomplete", incomplete.into()),
    ]);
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
