//! An inherited Cargo directory is a hint scoped to explicitly approved
//! parents. Do not run Cargo, read project config or choose a free directory.
use super::*;
use checkpoint_fs::{lexical_resolve, MAX_PATH_COMPONENTS};

pub(in crate::cleanup) struct Detection {
    pub target: Option<String>,
    pub status: &'static str,
}

fn invalid() -> CliError {
    error(
        "builds/path",
        "use an existing, non-symlink Cargo target directly under its approved build parent",
    )
}

fn approved(state: &Catalog, raw: &Path) -> Result<Option<String>, CliError> {
    if state.roots.is_empty() {
        return Ok(None);
    }
    let within = |p: &Path| {
        state
            .roots
            .iter()
            .any(|r| path_within(p, Path::new(&r.path)))
    };
    let normalized = lexical_resolve(raw);
    if !within(&normalized) {
        // An alias into an approved parent must not bypass its existing
        // claims. Check just the supplied name (or its closest existing
        // ancestor for a missing target), never enumerate directories.
        let existing = raw
            .ancestors()
            .take(MAX_PATH_COMPONENTS)
            .find_map(|p| real_path(p).ok());
        if within(raw) || existing.as_deref().is_some_and(within) {
            return Err(invalid());
        }
        return Ok(None);
    }
    // A relative "../builds/job" is common. Never collapse ".." through
    // a symlink or missing component into a different existing target.
    // Even if the final spelling happens to agree, e.g. link/../job,
    // all directory components consumed by ".." must be real too.
    if raw.components().count() > MAX_PATH_COMPONENTS {
        return Err(invalid());
    }
    for prefix in raw
        .ancestors()
        .filter(|p| p.ends_with(".."))
        .filter_map(Path::parent)
    {
        if !same_path(
            &real_path(prefix).map_err(|_| invalid())?,
            &lexical_resolve(prefix),
        ) {
            return Err(invalid());
        }
    }
    let resolved = real_path(raw).map_err(|_| invalid())?;
    let name = normalized.to_str().ok_or_else(invalid)?;
    if !same_path(&normalized, &resolved) || !resolved.is_dir() || state.parent(name).is_none() {
        return Err(invalid());
    }
    Ok(Some(name.to_owned()))
}

// Repeated under the catalog lock. claim_in rechecks the project and directory
// identities and enforces exclusive ownership before a session is published.
pub(in crate::cleanup) fn detect(state: &Catalog, cwd: &Path) -> Result<Detection, CliError> {
    let mut result = Detection {
        target: None,
        status: "none",
    };
    for variable in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
        let Some(path) = std::env::var_os(variable).filter(|p| !p.is_empty()) else {
            continue;
        };
        let target = approved(state, &cwd.join(path))?;
        if result.status == "none" {
            result.status = if target.is_some() {
                variable
            } else {
                "unregistered"
            };
            result.target = target;
            continue;
        }
        // Never claim one managed directory and let Cargo use another.
        match (result.target.as_deref(), target.as_deref()) {
            (None, None) => {}
            (Some(a), Some(b)) if same_path(Path::new(a), Path::new(b)) => {}
            _ => return Err(error(
                "builds/target-conflict",
                "CARGO_TARGET_DIR and CARGO_BUILD_TARGET_DIR disagree. Set just one or pass --target",
            )),
        }
    }
    Ok(result)
}

// A large reused target can take seconds to inspect. Do that work without
// blocking unrelated agents on the account lock. Only this exact released
// claim may carry a handoff forward. claim_in checks both identities and
// the current claim again under the lock. Any uncertainty means review.
pub(in crate::cleanup) fn verified_release(cwd: &Path, checkout_id: &str) -> Option<String> {
    if std::env::var_os("CARGO_TARGET_DIR").is_none()
        && std::env::var_os("CARGO_BUILD_TARGET_DIR").is_none()
    {
        return None;
    }
    let state = Catalog::read().ok()?;
    let path = detect(&state, cwd).ok()?.target?;
    let c = state.claims.iter().find(|c| {
        !c.review_only
            && c.checkout_id.as_deref() == Some(checkout_id)
            && same_path(Path::new(&c.path), Path::new(&path))
    })?;
    let ns = c.released?;
    let target = Path::new(&path);
    let parent = state.parent(&path)?.open().ok()?;
    let child = parent
        .open_child_root_no_xdev(target.file_name()?.to_str()?)
        .ok()?;
    if identity(&path).ok()? != c.identity {
        return None;
    }
    let mut size = measure::Size::default();
    size.walk(&child, target, 0).ok()?;
    (size.latest_ns <= i128::from(ns)).then(|| c.id.clone())
}
