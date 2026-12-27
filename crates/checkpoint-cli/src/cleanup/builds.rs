//! Build coordination and verified archival. Build IDs and worktree IDs are disjoint.
use super::*;
use crate::projects;
use checkpoint_fs::ntfs::{path_within, real_path, same_path};
use checkpoint_fs::process::{run_supervised, SuperviseError};
use checkpoint_fs::PlatformRootedDir;
use std::fs;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;

pub(super) mod allocation;
pub(super) mod automatic;
mod catalog;
mod inspect;
mod measure;
mod reclaim;
use catalog::{identity, lock_account, real, Root};
pub(super) use catalog::{Catalog, Claim, Owner};

pub(super) fn ownership() -> Result<(Vec<Owner>, String), CliError> {
    Catalog::read()?.ownership()
}
pub(super) use inspect::{dashboard, snapshot, validate_snapshot};

pub(super) fn live(opts: Options) -> Result<JsonObject, CliError> {
    inspect::scan(&Catalog::read()?, opts.idle, opts.sudo_scan)
}

fn usage() -> CliError {
    error(
        "cli/usage",
        "see ckpt builds --help for paths, commands and scan options",
    )
}

fn add_in(
    state: &mut Catalog,
    mut new: Root,
    allocate: Option<bool>,
) -> Result<(bool, bool), CliError> {
    if allocate == Some(true)
        && state.roots.iter().any(|r| {
            r.allocate
                && same_path(Path::new(&r.project), Path::new(&new.project))
                && !same_path(Path::new(&r.path), Path::new(&new.path))
        })
    {
        return Err(error("builds/default", "another parent allocates for this project. Disable it with builds add --no-allocate first"));
    }
    for r in &mut state.roots {
        if r.same_location(&new) {
            let old = r.allocate;
            r.allocate = allocate.unwrap_or(old);
            return Ok((old != r.allocate, r.allocate));
        }
        if r.identity == new.identity
            || path_within(Path::new(&r.path), Path::new(&new.path))
            || path_within(Path::new(&new.path), Path::new(&r.path))
        {
            return Err(error(
                "builds/overlap",
                format!("already covered by or overlaps {:?}", r.path),
            ));
        }
    }
    new.allocate = allocate.unwrap_or(false);
    let enabled = new.allocate;
    state.roots.push(new);
    Ok((true, enabled))
}

fn remove(parent: &str) -> Result<bool, CliError> {
    let path = std::path::absolute(parent)?;
    Catalog::edit(|state| {
        let within = |c: &Claim| Path::new(&c.path).parent() == Some(path.as_path());
        if state
            .claims
            .iter()
            .any(|c| within(c) && c.released.is_none())
        {
            return Err(error(
                "builds/claimed",
                "release outstanding claims before removing this parent",
            ));
        }
        let old = state.roots.len();
        state
            .roots
            .retain(|r| !same_path(Path::new(&r.path), &path));
        state.claims.retain(|c| !within(c));
        Ok(state.roots.len() != old)
    })
}

fn claim(checkout: &str, target: &str, agent: &str) -> Result<Claim, CliError> {
    let checkout = real(checkout)?;
    let tree = Path::new(&checkout);
    let held = PlatformRootedDir::open(tree)?;
    let _tree = super::lock_tree(tree)?;
    Catalog::edit(|state| {
        let (claim, _) = claim_in(state, &checkout, target, agent, "explicit", None)?;
        held.assert_path_binding(tree)?;
        Ok(claim)
    })
}

fn validate_checkout(r: &Root, checkout: &str) -> Result<(), CliError> {
    let tree = Path::new(checkout);
    let repo = projects::registered_project(Path::new(&r.project))?;
    if protect::top(tree).as_deref() != Some(tree)
        || !protect::repository(tree)?.is_some_and(|(common, _)| common == repo.common)
        || (tree != repo.dir
            && !protect::worktrees(&repo)?
                .iter()
                .any(|w| w.path.as_deref() == Some(tree) && w.prunable.is_none()))
    {
        return Err(error(
            "builds/checkout",
            "name the registered main checkout or one of its linked worktrees",
        ));
    }

    Ok(())
}

fn empty(child: &PlatformRootedDir) -> Result<bool, CliError> {
    Ok(child
        .walk_list(
            &child.walk_root()?,
            "",
            checkpoint_fs::ByteBudget::custom("empty build directory", 1),
        )
        .is_ok_and(|entries| entries.is_empty()))
}

pub(super) fn claim_in(
    state: &mut Catalog,
    checkout: &str,
    target: &str,
    agent: &str,
    source: &str,
    verified: Option<&str>,
) -> Result<(Claim, Option<Claim>), CliError> {
    if agent.trim().is_empty()
        || agent.len() > 128
        || agent.chars().any(crate::render::is_hidden_or_control)
    {
        return Err(error(
            "builds/agent",
            "give the agent a short printable name",
        ));
    }
    let checkout = real(checkout)?;
    let path = real(target)?;
    let r = state.parent(&path).ok_or_else(|| {
        error(
            "builds/unregistered",
            "add the target's immediate parent with ckpt builds add",
        )
    })?;
    let dir = r.open()?;
    validate_checkout(r, &checkout)?;
    let checkout_id = Some(identity(&checkout)?);
    let target = Path::new(&path);
    let name = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(usage)?;
    let child = dir.open_child_root_no_xdev(name)?;
    if protect::repository(target)?.is_some()
        || projects::state_dir().is_some_and(|d| d.starts_with(target))
        || child.metadata(".checkpoints")?.is_some()
    {
        return Err(error(
            "builds/target",
            "choose an external build directory outside repositories and state",
        ));
    }
    let identity = identity(&path)?;
    child.assert_path_binding(target)?;
    if state.claims.iter().any(|c| {
        c.released.is_none()
            && (same_path(Path::new(&c.path), Path::new(&path)) || c.identity == identity)
    }) {
        return Err(error(
            "builds/claimed",
            "an agent already holds this target. Check ckpt builds list",
        ));
    }
    // Cargo can treat another worktree's older sources as fresh. A release
    // ends the reservation, but only an empty target can change checkouts.
    // Match the directory identity even if the target has been renamed.
    if state.claims.iter().any(|c| {
        c.identity == identity
            && (c.checkout_id != checkout_id
                || !same_path(Path::new(&c.checkout), Path::new(&checkout)))
    }) && !empty(&child)?
    {
        return Err(error(
            "builds/checkout-mismatch",
            "this target may contain another checkout's build. Use an empty target or ckpt agent run --allocate",
        ));
    }
    let mut nonce = [0; 16];
    // waits: the Linux-only build coordinator reads a kernel nonce.
    fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let previous = state
        .claims
        .iter()
        .position(|c| same_path(Path::new(&c.path), target))
        .map(|i| state.claims.remove(i));
    // An environment variable can point at old, unowned data. An automatic
    // reservation must not silently turn that data into archive candidates.
    let review_only = source != "explicit"
        && !previous.as_ref().is_some_and(|c| {
            !c.review_only
                && c.identity == identity
                && c.checkout_id == checkout_id
                && same_path(Path::new(&c.checkout), Path::new(&checkout))
                && c.released.is_some()
                && verified == Some(&c.id)
        })
        && !empty(&child)?;
    child.assert_path_binding(target)?;
    if review_only && matches!(source, "allocated" | "reused") {
        return Err(error(
            "builds/changed",
            "allocated target changed before reservation",
        ));
    }
    let claim = Claim {
        source: source.into(),
        review_only,
        path,
        identity,
        checkout_id,
        checkout,
        agent: agent.to_owned(),
        id: format!("build-{:032x}", u128::from_le_bytes(nonce)),
        started: stamp(SystemTime::now()),
        released: None,
    };
    state.claims.push(claim.clone());
    Ok((claim, previous))
}

fn release(id: &str) -> Result<Claim, CliError> {
    Catalog::edit(|state| {
        if state
            .sessions
            .iter()
            .any(|s| s.is_active() && s.claim_id.as_deref() == Some(id))
        {
            return Err(error(
                "builds/in-session",
                "finish the owning agent session before releasing its build",
            ));
        }
        release_in(state, id)
    })
}

pub(super) fn release_in(state: &mut Catalog, id: &str) -> Result<Claim, CliError> {
    let record = state
        .claims
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| {
            error(
                "builds/unknown-claim",
                "claim no longer current. Check ckpt builds list",
            )
        })?;
    // Preserve the original time on a retry. Release is always about this
    // particular claim, even if its mount went away or its path was reused.
    if record.released.is_none() {
        record.released = Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|t| t.as_nanos().try_into().ok())
                .ok_or_else(|| {
                    error(
                        "builds/clock",
                        "invalid release time, check the system clock",
                    )
                })?,
        );
    }
    Ok(record.clone())
}

fn paths_match(c: &Claim) -> bool {
    real(&c.path).is_ok()
        && identity(&c.path).ok().as_ref() == Some(&c.identity)
        && real(&c.checkout).is_ok()
        && identity(&c.checkout).is_ok_and(|id| Some(id) == c.checkout_id)
}

fn launch(parsed: &ParsedArgs, c: &Claim) -> Result<(i32, bool), CliError> {
    let (program, args) = parsed.rest.split_first().ok_or_else(usage)?;
    if !paths_match(c) {
        return Err(error(
            "builds/changed",
            format!(
                "checkout or target changed before launch. Inspect claim {}",
                c.id
            ),
        ));
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&c.checkout)
        .env("CARGO_TARGET_DIR", &c.path)
        .env_remove("CARGO_BUILD_TARGET_DIR");
    if parsed.flag_bool("json") {
        command.stdout(std::io::stderr().as_fd().try_clone_to_owned()?);
    }
    let (status, drained) = run_supervised(&mut command).map_err(|err| match err {
        SuperviseError::BeforeSpawn(e) => error(
            "builds/spawn",
            format!(
                "could not start command ({e}). Check the target and release {} when done",
                c.id
            ),
        ),
        SuperviseError::Wait(e) => error(
            "builds/wait",
            format!(
                "could not confirm exit ({e}). Claim {} remains active",
                c.id
            ),
        ),
    })?;
    let exit = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    Ok((exit, drained && status.signal().is_none() && paths_match(c)))
}

pub(crate) fn run(parsed: &ParsedArgs, out: &mut impl Write) -> Result<i32, CliError> {
    let (cmd, args) = parsed
        .positional
        .split_first()
        .map_or(("list", &[][..]), |(c, a)| (c.as_str(), a));
    let has_child = !parsed.rest.is_empty();
    let allocate = match (
        parsed.flag_bool("allocate"),
        parsed.flag_bool("no-allocate"),
    ) {
        (false, false) => None,
        (on, off) if on != off && cmd == "add" => Some(on),
        _ => return Err(usage()),
    };
    if matches!(cmd, "plan" | "apply") && !has_child && (cmd == "apply") == parsed.flag_bool("yes")
    {
        return reclaim::run(parsed, out, cmd, args);
    }
    if parsed.flag_bool("yes") {
        return Err(usage());
    }
    if (cmd != "scan" && (parsed.flag("idle").is_some() || parsed.flag_bool("sudo-scan")))
        || (cmd == "run") != has_child
    {
        return Err(usage());
    }
    let mut exit = 0;
    let mut lines = Vec::new();
    let mut doc = JsonObject::from([("schema", 1.into())]);
    match (cmd, args) {
        ("list", []) => {
            let state = Catalog::read()?;
            doc = state.doc();
            lines.push(format!(
                "Registered build parents  ·  {}",
                state.roots.len()
            ));
            for r in &state.roots {
                lines.push(format!(
                    "  {:?}  for {:?}{}",
                    r.path,
                    r.project,
                    if r.allocate {
                        "  (automatic targets)"
                    } else {
                        ""
                    }
                ));
            }
            for c in &state.claims {
                lines.push(format!(
                    "  {}  {:?}  {:?}  {}  {:?}",
                    if c.released.is_some() {
                        "released"
                    } else {
                        "claimed"
                    },
                    c.agent,
                    c.path,
                    c.id,
                    c.checkout
                ));
            }
        }
        ("add", [project, parent]) => {
            let (changed, enabled) =
                Catalog::edit(|state| add_in(state, Root::locate(project, parent)?, allocate))?;
            doc.set("changed", changed.into());
            doc.set("allocate", enabled.into());
            lines.push(format!(
                "Registered {parent:?} for {project:?}. Automatic targets {}. Inspect with ckpt builds scan.",
                if enabled { "on" } else { "off" }
            ));
        }
        ("remove", [parent]) => {
            let changed = remove(parent)?;
            doc.set("changed", changed.into());
            lines.push(format!(
                "Forgot build registration for {parent:?}. No files removed."
            ));
        }
        ("scan", []) => {
            let idle = stale::parse_age(parsed.flag("idle").unwrap_or("24h")).ok_or_else(usage)?;
            let sudo = crate::ws_sudo_scan::sudo_scan_requested(parsed.flag_bool("sudo-scan"))?;
            doc = inspect::scan(&Catalog::read()?, idle, sudo)?;
            if inspect::incomplete(&doc) {
                exit = 3
            }
            dashboard(&doc, &mut lines, true);
        }
        ("claim" | "run", [checkout, target, agent]) => {
            let mut c = claim(checkout, target, agent)?;
            if cmd == "run" {
                let (code, finished) = launch(parsed, &c)?;
                exit = code;
                doc.set("exit_code", i64::from(exit).into());
                doc.set("release_pending", (!finished).into());
                if finished {
                    c = release(&c.id)?;
                    lines.push(format!("Released {} after child exit {exit}", c.id));
                } else {
                    lines.push(format!(
                        "Claim {} remains active after child exit {exit}. Verify paths and stop all writers before release.", c.id
                    ));
                }
            } else {
                lines.push(format!(
                    "Claimed {:?} for {:?}. Finish with ckpt builds release {}",
                    c.path, c.agent, c.id
                ));
            }
            doc.set("claim", c.value());
        }
        ("release", [id]) => {
            let c = release(id)?;
            doc.set("claim", c.value());
            lines.push(format!("Released {}. No files removed.", c.id));
        }
        _ => return Err(usage()),
    }
    doc.set("action", cmd.into());
    emit(parsed, &doc.into(), &lines, out)?;
    Ok(exit)
}
