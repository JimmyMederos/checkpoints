//! Records the commit `ckpt --version` prints (`version.rs`).
//!
//! A release build sets `CKPT_BUILD_COMMIT` itself and that value is used as
//! is (set it empty to record none). Otherwise, when this crate is built from
//! its own git checkout, the short commit is recorded, with `+dirty` when a
//! tracked file differs from it. Anything else (no git, a source tarball, a
//! copy vendored inside some other repository, a git that fails) records
//! nothing and the build goes on. No network, no dependencies.

use std::path::{Path, PathBuf};
use std::process::Command;

const VAR: &str = "CKPT_BUILD_COMMIT";

fn main() {
    println!("cargo:rerun-if-env-changed={VAR}");
    if let Ok(given) = std::env::var(VAR) {
        println!("cargo:rustc-env={VAR}={given}");
        return;
    }
    let Some(manifest) = std::env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from) else {
        return;
    };
    // The workspace root: crates/checkpoint-cli -> crates -> root.
    let Some(root) = manifest.parent().and_then(Path::parent) else {
        return;
    };
    if let Some(commit) = commit_of(root) {
        println!("cargo:rustc-env={VAR}={commit}");
    }
}

/// `git` in `root`, trimmed stdout on success.
fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8(out.stdout).ok()?.trim().to_string())
}

fn commit_of(root: &Path) -> Option<String> {
    // Only this crate's own checkout: a tarball unpacked inside another
    // repository must not borrow that repository's commit.
    let top = PathBuf::from(git(root, &["rev-parse", "--show-toplevel"])?);
    if top.canonicalize().ok()? != root.canonicalize().ok()? {
        return None;
    }
    let commit = git(root, &["rev-parse", "--short=12", "HEAD"])?;
    if commit.is_empty() {
        return None;
    }
    watch(root);
    let dirty = !git(root, &["status", "--porcelain", "--untracked-files=no"])?.is_empty();
    Some(if dirty {
        format!("{commit}+dirty")
    } else {
        commit
    })
}

/// Run again when the commit or the dirty mark can have changed: HEAD, the
/// branch it names, packed refs, the index, and the sources and manifests the
/// binary is built from (test and doc edits do not rebuild the binary).
fn watch(root: &Path) {
    let mut paths = Vec::new();
    for name in ["HEAD", "index", "packed-refs"] {
        paths.extend(git(root, &["rev-parse", "--git-path", name]));
    }
    if let Some(branch) = git(root, &["symbolic-ref", "-q", "HEAD"]) {
        paths.extend(git(root, &["rev-parse", "--git-path", &branch]));
    }
    let mut paths: Vec<PathBuf> = paths.into_iter().map(|p| root.join(p)).collect();
    paths.extend(["Cargo.toml", "Cargo.lock"].map(|name| root.join(name)));
    if let Ok(crates) = std::fs::read_dir(root.join("crates")) {
        for entry in crates.flatten() {
            paths.extend(["src", "Cargo.toml", "build.rs"].map(|name| entry.path().join(name)));
        }
    }
    // A path that does not exist would make cargo run this script every time.
    for path in paths.iter().filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}
