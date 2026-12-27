//! Recognize individual Cargo executables, never authorize a directory.
//! Reject mixed layouts even when only one executable could be selected.
use super::*;
use checkpoint_fs::ByteBudget;
use std::collections::BTreeMap;

fn unsupported(rel: &str) -> CliError {
    error(
        "builds/unsupported",
        format!("cannot verify the Cargo layout or output at {rel:?}. Keep this target"),
    )
}

fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn digest(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn fingerprint(name: &str) -> bool {
    let stem = name.strip_suffix(".json").unwrap_or(name);
    name == "invoked.timestamp"
        || (token(stem)
            && matches!(
                stem.split_once('-'),
                Some((
                    "dep" | "output" | "test" | "lib" | "bin" | "example" | "build" | "run",
                    _
                ))
            ))
}

fn artifact(name: &str, extensions: &[&str]) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(stem, ext)| token(stem) && extensions.contains(&ext))
}

// Ok(true) selects an executable. Ok(false) keeps recognized Cargo data.
fn layout(rel: &str, dir: bool) -> Result<bool, CliError> {
    let parts: Vec<_> = rel.split('/').collect();
    let keep = Ok(false);
    let ["debug" | "release", tail @ ..] = parts.as_slice() else {
        return match (parts.as_slice(), dir) {
            (["CACHEDIR.TAG" | ".rustc_info.json" | ".cargo-lock"], false) | (["tmp"], true) => {
                keep
            }
            _ => Err(unsupported(rel)),
        };
    };
    let (name, hash) = match (tail, dir) {
        ([] | ["deps" | "build" | "examples" | "incremental" | ".fingerprint"], true)
        | ([".cargo-artifact-lock" | ".cargo-build-lock" | ".cargo-lock"], false) => return keep,
        (["incremental", name] | ["incremental", _, name], true) if token(name) => return keep,
        (["incremental", _, name] | ["incremental", _, _, name], false)
            if artifact(name, &["o", "bin", "rmeta", "lock"]) =>
        {
            return keep
        }
        ([".fingerprint" | "build", pkg], true) if token(pkg) => return keep,
        (["build", _, id] | ["build", _, id, "out" | "fingerprint"], true) if digest(id) => {
            return keep
        }
        ([".fingerprint", _, name] | ["build", _, _, "fingerprint", name], false)
            if fingerprint(name) =>
        {
            return keep
        }
        ([name], false) if token(name) => return Ok(true),
        ([name] | ["deps", name], false) => (*name, None),
        (["build", _, id, "out", name], false) => (*name, Some(*id)),
        _ => return Err(unsupported(rel)),
    };
    if artifact(name, &["d", "rlib", "rmeta", "so"]) {
        return keep;
    }
    match name.rsplit_once('-') {
        Some((stem, id)) if token(stem) && digest(id) && hash.is_none_or(|h| h == id) => Ok(true),
        _ => Err(unsupported(rel)),
    }
}

pub(super) fn inspect(
    target: &Path,
    held: &PlatformRootedDir,
    released: u64,
) -> Result<Vec<Binary>, CliError> {
    if !measure::cargo(held)? {
        return Err(error(
            "builds/unsupported",
            "Cargo signature missing from target",
        ));
    }
    let mut size = measure::Size::default();
    let mut outputs = Vec::new();
    let mut links = BTreeMap::new();
    size.visit(held, target, 0, &mut |path, meta| {
        // real-path: strip only the prefix used to build this exact walk entry.
        let rel = path
            .strip_prefix(target)
            .ok()
            .and_then(Path::to_str)
            .ok_or_else(changed)?;
        // Cargo shares library metadata with its incremental cache. All
        // names of those retained inodes must be inside this same target.
        if meta.is_file() && meta.nlink() != 1 {
            if !rel.ends_with(".rmeta") && !rel.ends_with(".rlib") {
                return Err(unsupported(rel));
            }
            let remaining = links
                .entry((meta.dev(), meta.ino()))
                .or_insert(meta.nlink());
            *remaining = remaining.checked_sub(1).ok_or_else(changed)?;
        }
        if layout(rel, meta.is_dir())? {
            if outputs.len() == 32 {
                return Err(error(
                    "builds/limit",
                    "too many executables for one archive",
                ));
            }
            outputs.push((rel.to_owned(), meta.clone()));
        }
        Ok(())
    })?;
    if size.latest_ns > i128::from(released) {
        return Err(error("builds/changed", "target changed after release"));
    }
    if links.values().any(|n| *n != 0) {
        return Err(error(
            "builds/unsupported",
            "a hard link extends outside this target",
        ));
    }
    if outputs.is_empty() {
        return Err(error("builds/no-output", "no eligible Cargo executables"));
    }
    outputs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut names = BTreeSet::new();
    let mut files = Vec::new();
    for (rel, meta) in outputs {
        // A dep-info file for a different path is insufficient evidence.
        let info = held
            .read_file_bounded(
                &format!("{rel}.d"),
                ByteBudget::custom("Cargo dep-info", 4 << 20),
            )?
            .ok_or_else(|| unsupported(&rel))?;
        let rule = format!("{}: ", target.join(&rel).display());
        if !info.split(|b| *b == b'\n').any(|line| {
            line.strip_prefix(rule.as_bytes())
                .is_some_and(|deps| !deps.is_empty())
        }) {
            return Err(unsupported(&rel));
        }
        let file = Binary::external(held, &rel, &meta).ok_or_else(|| unsupported(&rel))?;
        if !names.insert(file.path.clone()) {
            return Err(error(
                "builds/unsupported",
                "two Cargo outputs have the same recovery name",
            ));
        }
        files.push(file);
    }
    Ok(files)
}

// Hold Cargo's existing locks during compression and removal. Never create
// a missing lock file or wait behind a running build.
pub(super) fn lock_profiles(
    held: &PlatformRootedDir,
    files: &[Binary],
) -> Result<Vec<fs::File>, CliError> {
    let mut locks = Vec::new();
    for profile in ["debug", "release"] {
        if !files
            .iter()
            .any(|file| file.source().split('/').next() == Some(profile))
        {
            continue;
        }
        for name in [".cargo-lock", ".cargo-artifact-lock", ".cargo-build-lock"] {
            if let Some(lock) = held.open_regular_file(&format!("{profile}/{name}"))? {
                // waits: Linux-only, nonblocking advisory lock.
                lock.try_lock()
                    .map_err(|_| error("builds/in-use", "Cargo still holds a build lock"))?;
                locks.push(lock);
            } else if name == ".cargo-lock" {
                return Err(unsupported(&format!("{profile}/{name}")));
            }
        }
    }
    Ok(locks)
}
