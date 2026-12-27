//! Opt-in Cargo target allocation. Only an allocation recorded by this
//! account is a reuse candidate. Names in a build parent carry no authority.
use super::*;
use checkpoint_workspace::activity;
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

fn changed() -> CliError {
    error(
        "builds/changed",
        "build parent or target changed. Check ckpt builds list",
    )
}

fn default_root<'a>(state: &'a Catalog, project: &str) -> Option<&'a Root> {
    state
        .roots
        .iter()
        .find(|r| r.allocate && same_path(Path::new(&r.project), Path::new(project)))
}

fn cache_path(project: &str) -> Result<PathBuf, CliError> {
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = absolute("XDG_CACHE_HOME")
        .or_else(|| absolute("HOME").map(|p| p.join(".cache")))
        .ok_or_else(|| {
            error(
                "builds/cache",
                "set XDG_CACHE_HOME or HOME to an absolute path",
            )
        })?;
    let key = checkpoint_format::sha256_hex(project.as_bytes());
    Ok(base.join(format!("ckpt-cargo-{}", &key[..20])))
}

fn private(dir: &PlatformRootedDir) -> Result<(), CliError> {
    let (owner, mode) = dir.owner_and_mode()?;
    if Some(owner) != checkpoint_fs::account::effective_uid() || mode & 0o077 != 0 {
        return Err(error(
            "builds/cache",
            "use a private Cargo cache owned by this account",
        ));
    }
    Ok(())
}

// Refuse aliases and repositories before making even a missing cache base.
// Walk only from an already existing, resolved directory, one name at a time.
fn register_cache(state: &mut Catalog, project: &str, path: &Path) -> Result<(), CliError> {
    if state
        .roots
        .iter()
        .any(|r| path_within(path, Path::new(&r.path)) || path_within(Path::new(&r.path), path))
        || projects::state_dir().is_some_and(|d| path_within(path, &d) || path_within(&d, path))
        || path != checkpoint_fs::lexical_resolve(path)
    {
        return Err(error(
            "builds/cache",
            "keep the automatic cache outside registered parents and account state",
        ));
    }
    let mut current = path;
    let mut missing = Vec::new();
    while !current.try_exists()? {
        missing.push(
            current
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(changed)?,
        );
        current = current.parent().ok_or_else(changed)?;
    }
    if !same_path(&real_path(current)?, current) || protect::repository(current)?.is_some() {
        return Err(error("builds/cache", "choose a real cache directory outside Git or set a build parent with builds add --allocate"));
    }
    let mut dir = PlatformRootedDir::open(current)?;
    for name in missing.into_iter().rev() {
        dir = dir.create_private_child_root(name)?;
    }
    private(&dir)?;
    dir.assert_path_binding(path)?;
    add_in(
        state,
        Root::locate(project, path.to_str().ok_or_else(changed)?)?,
        None,
    )?;
    Ok(())
}

fn eligible(state: &Catalog, c: &Claim, parent: &Path) -> bool {
    c.managed()
        && !c.review_only
        && c.released.is_some()
        && Path::new(&c.path)
            .parent()
            .is_some_and(|p| same_path(p, parent))
        && !state.active_for(c)
}

struct Candidate {
    empty: bool,
    id: String,
    path: String,
    // Keep Cargo's existing advisory locks until we publish our claim.
    _locks: Vec<fs::File>,
}

fn inspect(parent: &PlatformRootedDir, c: &Claim, warm: bool) -> Result<Candidate, CliError> {
    let target = Path::new(&c.path);
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(changed)?;
    let dir = parent.open_child_root_no_xdev(name)?;
    private(&dir)?;
    let released = c.released.ok_or_else(changed)?;
    if identity(&c.path)? != c.identity
        || UNIX_EPOCH + Duration::from_nanos(released) > SystemTime::now()
    {
        return Err(changed());
    }
    // Cargo can report Fresh for different sources in a second worktree
    // with older mtimes. Never transfer compiled output across checkouts.
    // claim_in repeats the empty check when those identities differ.
    if !warm && !empty(&dir)? {
        return Err(changed());
    }
    let mut size = measure::Size::default();
    let mut links = BTreeMap::new();
    let mut locks = Vec::new();
    let mut empty = true;
    size.visit(&dir, target, 0, &mut |path, meta| {
        empty = false;
        if meta.is_file() && meta.nlink() > 1 {
            let n = links
                .entry((meta.dev(), meta.ino()))
                .or_insert(meta.nlink());
            *n = n.checked_sub(1).ok_or_else(changed)?;
        }
        if matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some(".cargo-lock" | ".cargo-build-lock" | ".cargo-artifact-lock")
        ) {
            // real-path: this is the exact prefix used by the directory walk.
            let rel = path
                .strip_prefix(target)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(changed)?;
            let lock = dir.open_regular_file(rel)?.ok_or_else(changed)?;
            // waits: never wait behind a running Cargo job.
            lock.try_lock().map_err(|_| changed())?;
            locks.push(lock);
        }
        Ok(())
    })?;
    if size.latest_ns > i128::from(released)
        || size.mixed
        || links.values().any(|n| *n != 0)
        || (!empty && !measure::cargo(&dir)?)
    {
        return Err(changed());
    }
    Ok(Candidate {
        empty,
        id: c.id.clone(),
        path: c.path.clone(),
        _locks: locks,
    })
}

fn best(state: &Catalog, root: &Root, checkout: &Path, checkout_id: &str) -> Option<Candidate> {
    let mut choices: Vec<_> = state
        .claims
        .iter()
        .filter(|c| eligible(state, c, Path::new(&root.path)))
        .collect();
    if choices.is_empty() {
        return None;
    }
    let warm = |c: &Claim| {
        c.checkout_id.as_deref() == Some(checkout_id) && same_path(Path::new(&c.checkout), checkout)
    };
    choices.sort_by_key(|c| (!warm(c), std::cmp::Reverse(c.released)));
    let (holders, scan) = activity::inventory_holders(choices.iter().map(|c| Path::new(&c.path)));
    let parent = root.open().ok()?;
    // A reservation coordinates participating agents. Other observable
    // holders veto reuse too. Archiving separately requires a complete scan.
    scan?;
    // Prefer a warm build to a more recent no-op job. Bound the number
    // of old targets inspected when many of them are no longer eligible.
    const MAX_CANDIDATES: usize = 8;
    let mut fallback = None;
    for c in choices
        .into_iter()
        .filter(|c| {
            let path = Path::new(&c.path);
            holders.get(path).is_some_and(|n| *n == 0)
        })
        .take(MAX_CANDIDATES)
    {
        if fallback.is_some() && !warm(c) {
            break;
        }
        if let Ok(candidate) = inspect(&parent, c, warm(c)) {
            if !candidate.empty {
                return Some(candidate);
            }
            fallback.get_or_insert(candidate);
        }
    }
    fallback
}

pub(in crate::cleanup) struct Plan {
    parent: PathBuf,
    cache: bool,
    candidate: Option<Candidate>,
    fresh: Option<(PlatformRootedDir, String, PlatformRootedDir)>,
}

impl Plan {
    // Scan before taking the account lock. Never hold up other projects
    // during a walk of a warm Cargo directory.
    pub(in crate::cleanup) fn prepare(
        parsed: &ParsedArgs,
        project: &str,
        checkout: &Path,
        checkout_id: &str,
    ) -> Result<Option<Self>, CliError> {
        let force = parsed.flag_bool("allocate");
        let inherited = || {
            ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
                .iter()
                .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
        };
        if parsed.flag("target").is_some()
            || parsed.flag_bool("no-allocate")
            || (!force && inherited())
        {
            return Ok(None);
        }
        let state = Catalog::read()?;
        let (parent, cache) = match default_root(&state, project) {
            Some(root) => (PathBuf::from(&root.path), false),
            None if force => (cache_path(project)?, true),
            None => return Ok(None),
        };
        let candidate = state
            .roots
            .iter()
            .find(|r| {
                same_path(Path::new(&r.path), &parent)
                    && same_path(Path::new(&r.project), Path::new(project))
            })
            .and_then(|r| best(&state, r, checkout, checkout_id));
        Ok(Some(Self {
            parent,
            cache,
            candidate,
            fresh: None,
        }))
    }

    pub(in crate::cleanup) fn claim(
        &mut self,
        state: &mut Catalog,
        project: &str,
        checkout: &str,
        agent: &str,
    ) -> Result<(Claim, Option<Claim>), CliError> {
        match default_root(state, project) {
            Some(root) if !self.cache && same_path(Path::new(&root.path), &self.parent) => {}
            None if self.cache => {
                if !state
                    .roots
                    .iter()
                    .any(|r| same_path(Path::new(&r.path), &self.parent))
                {
                    register_cache(state, project, &self.parent)?;
                }
            }
            _ => return Err(changed()),
        }
        let r = state
            .roots
            .iter()
            .find(|r| {
                same_path(Path::new(&r.path), &self.parent)
                    && same_path(Path::new(&r.project), Path::new(project))
            })
            .ok_or_else(changed)?;
        let parent = r.open()?;
        if self.cache {
            private(&parent)?;
        }
        validate_checkout(r, checkout)?;
        // A contender may have reserved and released our preferred target
        // during the walk. Only the original claim can pass this check.
        if let Some(choice) = &self.candidate {
            if state.claims.iter().any(|c| {
                c.id == choice.id
                    && same_path(Path::new(&c.path), Path::new(&choice.path))
                    && eligible(state, c, &self.parent)
                    && identity(&c.path).ok().as_ref() == Some(&c.identity)
            }) {
                return claim_in(
                    state,
                    checkout,
                    &choice.path,
                    agent,
                    "reused",
                    Some(&choice.id),
                );
            }
        }
        let (name, child) = parent.create_private_dir("ckpt-target")?;
        let path = self.parent.join(&name);
        let (parent, _, child) = self.fresh.insert((parent, name, child));
        child.assert_path_binding(&path)?;
        parent.sync_held_directory()?;
        let result = claim_in(
            state,
            checkout,
            path.to_str().ok_or_else(changed)?,
            agent,
            "allocated",
            None,
        )?;
        child.assert_path_binding(&path)?;
        Ok(result)
    }

    pub(in crate::cleanup) fn commit(&mut self) {
        self.fresh = None;
    }
}

impl Drop for Plan {
    fn drop(&mut self) {
        if let Some((parent, name, child)) = self.fresh.take() {
            if child.assert_path_binding(&self.parent.join(&name)).is_ok() {
                let _ = parent.remove_empty_dir_no_xdev(&name);
            }
        }
    }
}

// Failed launch only. An unexpected entry must always survive.
pub(in crate::cleanup) fn undo_empty(state: &Catalog, c: &Claim) {
    if let (Some(r), Some(name)) = (
        state.parent(&c.path),
        Path::new(&c.path).file_name().and_then(|n| n.to_str()),
    ) {
        if let Ok(parent) = r.open() {
            if identity(&c.path).ok().as_ref() == Some(&c.identity) {
                let _ = parent.remove_empty_dir_no_xdev(name);
            }
        }
    }
}
