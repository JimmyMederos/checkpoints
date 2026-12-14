//! The commit a build from a git checkout records (`build.rs`). Shared with
//! the library's tests, which include this file, so it is plain std.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The variable the commit is passed in (`version.rs` reads it).
pub const VAR: &str = "CKPT_BUILD_COMMIT";

/// This crate's manifest, relative to the repository root.
const OWN_MANIFEST: &str = "crates/checkpoint-cli/Cargo.toml";

/// What a checkout build records, and what to watch so it stays true.
pub struct Found {
    /// The short commit, with `+dirty` when a watched source differs.
    pub commit: String,
    /// Existing paths whose change can change `commit`.
    pub watch: Vec<PathBuf>,
}

/// What the build records for `--version`: `given` (the variable's value,
/// empty included, which records none) when the build named one, else the
/// checkout's commit; and the paths to watch for it.
pub fn record(given: Option<String>, manifest: &Path) -> (Option<String>, Vec<PathBuf>) {
    if given.is_some() {
        return (given, Vec::new());
    }
    match from_checkout(manifest) {
        Some(found) => (Some(found.commit), found.watch),
        None => (None, Vec::new()),
    }
}

/// `git` in `root`, trimmed stdout on success. The variables a hook or
/// `rebase --exec` sets would point git at another repository or index.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_PREFIX")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}

/// The commit of the checkout `manifest` (this crate's directory) sits in,
/// or `None` unless that checkout is this repository: its toplevel is two
/// levels up and tracks this crate's manifest at its own path. A copy
/// vendored or unpacked inside some other repository records nothing rather
/// than that repository's commit.
pub fn from_checkout(manifest: &Path) -> Option<Found> {
    let root = manifest.parent()?.parent()?;
    // Canonical forms only for the identity checks: on Windows
    // `canonicalize` gives a verbatim `\\?\` path, which git cannot take as
    // `-C` and which turns git's forward slashes into literal names.
    let canonical = root.canonicalize().ok()?;
    if manifest.canonicalize().ok()? != canonical.join("crates").join("checkpoint-cli") {
        return None;
    }
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    if top.canonicalize().ok()? != canonical {
        return None;
    }
    git(root, &["ls-files", "--error-unmatch", "--", OWN_MANIFEST])?;
    let commit = git(root, &["rev-parse", "--short=12", "HEAD"])?;
    if commit.is_empty() {
        return None;
    }
    let sources = sources(root);
    // Dirty means a source the binary is built from differs, the same paths
    // that are watched: a doc edit neither marks the build nor reruns it.
    let mut status = vec!["status", "--porcelain", "--untracked-files=no", "--"];
    let relative: Vec<String> = sources
        .iter()
        .filter_map(|path| path.strip_prefix(root).ok())
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .collect();
    status.extend(relative.iter().map(String::as_str));
    let dirty = !git(root, &status)?.is_empty();
    let mut watch = git_files(root);
    watch.extend(sources);
    Some(Found {
        commit: if dirty {
            format!("{commit}+dirty")
        } else {
            commit
        },
        watch,
    })
}

/// HEAD, the index, packed refs and the branch HEAD names. A branch that is
/// only in packed-refs (after a clone or gc) gets its loose file on the next
/// commit, so the nearest directory that exists is watched instead: cargo
/// sees a file appear under it.
fn git_files(root: &Path) -> Vec<PathBuf> {
    let path = |name: &str| git(root, &["rev-parse", "--git-path", name]).map(|p| root.join(p));
    let mut out: Vec<PathBuf> = ["HEAD", "index", "packed-refs"]
        .iter()
        .filter_map(|name| path(name))
        .collect();
    if let Some(branch) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
        let mut at = path(&branch);
        // Never above the refs directory itself.
        while let Some(candidate) = at.filter(|c| c.components().any(|p| p.as_os_str() == "refs")) {
            if candidate.exists() {
                out.push(candidate);
                break;
            }
            at = candidate.parent().map(Path::to_path_buf);
        }
    }
    out.retain(|path| path.exists());
    out
}

/// The manifests and every crate's `src`, `Cargo.toml` and `build.rs`, as
/// far as they exist (a path that does not exist makes cargo rerun every
/// time).
fn sources(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = ["Cargo.toml", "Cargo.lock"]
        .iter()
        .map(|name| root.join(name))
        .collect();
    if let Ok(crates) = std::fs::read_dir(root.join("crates")) {
        let mut dirs: Vec<PathBuf> = crates.flatten().map(|entry| entry.path()).collect();
        dirs.sort();
        for dir in dirs {
            out.extend(["src", "Cargo.toml", "build.rs", "build"].map(|name| dir.join(name)));
        }
    }
    out.retain(|path| path.exists());
    out
}
