//! Build output the tree's own toolchains say they made: the third source of
//! a workspace's policy, used only when no `.ckptignore` applies.
//!
//! `.gitignore` is NOT the policy. It lists `.env`, secrets, IDE state,
//! `.claude/` and notes beside the build output, and a reclaim would delete
//! those unsaved. A directory is build output here only when every one of
//! these holds:
//!
//! - git ignores it: `git ls-files --others --ignored --exclude-standard
//!   --directory` lists it (or a directory above it), and `git check-ignore`
//!   then confirms the directory itself. Both run in the tree, so they read
//!   its own `.gitignore` files, the repository's `info/exclude` (shared by
//!   every linked worktree) and the user's `core.excludesFile`;
//! - it, and every directory above it up to the tree's root, is a real
//!   directory: not a link, not a junction, not any other reparse point;
//! - it carries a toolchain fingerprint, itself a regular file ([`Kind`]).
//!
//! Each root becomes an ANCHORED pattern (`/src/Foo/obj`), so the matching of
//! a `.ckptignore` applies unchanged. Nested roots count (a monorepo's
//! `packages/*/node_modules`); nothing below `.git`, and nothing below a
//! root already found, is looked at. When git cannot answer, nothing is
//! detected: the tree is then all project data, which saves more than needed
//! but never frees anything unsaved.

use std::io::Read;
use std::path::Path;

use crate::git;

/// The toolchain fingerprints. Each one is a file the toolchain itself
/// writes, never one a person would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A `CACHEDIR.TAG` carrying the signature of the Cache Directory
    /// Tagging specification (Cargo's `target/`, and other caches). Backup
    /// tools already skip such a directory (`tar --exclude-caches`).
    CacheDir,
    /// `node_modules/` beside a `package.json`.
    Node,
    /// `obj/` holding NuGet's `project.assets.json`, beside a project file.
    DotnetObj,
    /// `bin/` beside a project file whose `obj/` holds
    /// `project.assets.json`.
    DotnetBin,
    /// A CMake build directory: its `CMakeCache.txt`.
    Cmake,
    /// A Python virtual environment: its `pyvenv.cfg`.
    PythonVenv,
}

impl Kind {
    /// The name in `--json` (`policy.roots[].kind`).
    pub fn name(self) -> &'static str {
        match self {
            Kind::CacheDir => "cachedir-tag",
            Kind::Node => "node",
            Kind::DotnetObj => "dotnet-obj",
            Kind::DotnetBin => "dotnet-bin",
            Kind::Cmake => "cmake",
            Kind::PythonVenv => "python-venv",
        }
    }
}

/// One detected directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedRoot {
    /// Relative to the tree, `/`-separated, without a leading `/`.
    pub path: String,
    pub kind: Kind,
    /// The fingerprint, in words: `CACHEDIR.TAG`, `package.json beside it`.
    pub fingerprint: String,
}

impl DetectedRoot {
    /// The anchored `.ckptignore` pattern.
    pub fn pattern(&self) -> String {
        format!("/{}", self.path)
    }
}

/// The CACHEDIR.TAG signature (<https://bford.info/cachedir/>).
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// The first line CMake writes into every `CMakeCache.txt`.
const CMAKE_CACHE_HEADER: &[u8] = b"# This is the CMakeCache file.";
/// How much of git's listing of ignored paths is read. A tree whose
/// ignored files are listed one by one past this is not detected at all.
const LISTING_MOST: u64 = 32 * 1024 * 1024;
/// How deep below a directory git lists as ignored a fingerprint is looked
/// for (Visual Studio's CMake builds sit at `out/build/<preset>`).
const DESCENT_DEPTH: usize = 3;
/// How many directories, in all, are listed while looking below ignored
/// directories that carry no fingerprint themselves.
const DESCENT_BUDGET: usize = 4096;

/// The build output in `tree`, sorted by path. Empty when git does not
/// answer, the tree is not in a repository, or nothing qualifies.
pub fn detect(tree: &Path) -> Vec<DetectedRoot> {
    let Some(listed) = ignored_directories(tree) else {
        return Vec::new();
    };
    let found = fingerprinted(tree, &listed);
    confirmed_by_git(tree, found)
}

/// The directories git lists as ignored, sorted, as safe relative paths.
fn ignored_directories(tree: &Path) -> Option<Vec<String>> {
    let out = git::run_raw_most(
        tree,
        &[],
        &[],
        None,
        None,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
        Some(LISTING_MOST),
    )
    .ok()?;
    if out.code != 0 {
        return None;
    }
    let mut dirs: Vec<String> = out
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|raw| std::str::from_utf8(raw).ok())
        .filter_map(|path| path.strip_suffix('/'))
        .filter(|path| safe_relative(path))
        .map(str::to_string)
        .collect();
    dirs.sort();
    dirs.dedup();
    Some(dirs)
}

/// A relative path that can be an anchored pattern naming exactly itself:
/// no empty, `.` or `..` component, nothing below `.git`, and no character
/// a `.ckptignore` line treats specially or trims (`*`, line terminators,
/// whitespace at either end of a name).
fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('*')
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.eq_ignore_ascii_case(".git")
                && part.trim() == part
                && !part
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\\'))
        })
}

/// The listed directories that carry a fingerprint, and fingerprinted
/// directories found below listed ones that do not.
fn fingerprinted(tree: &Path, listed: &[String]) -> Vec<DetectedRoot> {
    let mut found: Vec<DetectedRoot> = Vec::new();
    let mut budget = DESCENT_BUDGET;
    for path in listed {
        if covered(&found, path) || !real_chain(tree, path) {
            continue;
        }
        if let Some(root) = fingerprint(tree, path) {
            found.push(root);
            continue;
        }
        // Everything below an ignored directory is ignored too: look a few
        // levels down, breadth first and in name order, within a budget.
        if holds_repository(&tree.join(path)) {
            continue;
        }
        let mut level = vec![path.clone()];
        for _ in 0..DESCENT_DEPTH {
            let mut next = Vec::new();
            for dir in &level {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                for child in real_subdirectories(tree, dir) {
                    if covered(&found, &child) {
                        continue;
                    }
                    match fingerprint(tree, &child) {
                        Some(root) => found.push(root),
                        // A nested repository keeps its own rules.
                        None if holds_repository(&tree.join(&child)) => {}
                        None => next.push(child),
                    }
                }
            }
            level = next;
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    found
}

/// Is `path` a root already found, or below one?
fn covered(found: &[DetectedRoot], path: &str) -> bool {
    found.iter().any(|root| {
        // real-path: tree-relative names as git spells them, compared as the
        // patterns made of them will be (byte for byte, letter case included).
        path == root.path
            || path
                .strip_prefix(root.path.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Only roots git itself says it ignores survive (`git check-ignore`). A
/// directory listed only because everything in it is ignored is not ignored
/// itself, and neither is one holding a tracked file.
fn confirmed_by_git(tree: &Path, found: Vec<DetectedRoot>) -> Vec<DetectedRoot> {
    if found.is_empty() {
        return found;
    }
    let mut input = Vec::new();
    for root in &found {
        input.extend_from_slice(root.path.as_bytes());
        input.extend_from_slice(b"/\0");
    }
    let Ok(out) = git::run_raw_most(
        tree,
        &[],
        &[],
        None,
        Some(input),
        &["check-ignore", "-z", "--stdin"],
        Some(LISTING_MOST),
    ) else {
        return Vec::new();
    };
    // 0: some are ignored; 1: none is; anything else is no answer.
    if out.code != 0 {
        return Vec::new();
    }
    let ignored: Vec<&[u8]> = out.stdout.split(|byte| *byte == 0).collect();
    found
        .into_iter()
        .filter(|root| {
            let mut want = root.path.as_bytes().to_vec();
            want.push(b'/');
            ignored.contains(&want.as_slice())
        })
        .collect()
}

/// The fingerprint of the directory at `rel`, if it has one.
fn fingerprint(tree: &Path, rel: &str) -> Option<DetectedRoot> {
    let dir = tree.join(rel);
    let (parent, name) = match rel.rsplit_once('/') {
        Some((parent, name)) => (tree.join(parent), name),
        None => (tree.to_path_buf(), rel),
    };
    let found = |kind: Kind, fingerprint: String| {
        Some(DetectedRoot {
            path: rel.to_string(),
            kind,
            fingerprint,
        })
    };
    if starts_with(&dir.join("CACHEDIR.TAG"), CACHEDIR_SIGNATURE) {
        return found(Kind::CacheDir, "CACHEDIR.TAG".to_string());
    }
    if name == "node_modules" && regular_file(&parent.join("package.json")) {
        return found(Kind::Node, "package.json beside it".to_string());
    }
    if name == "obj" || name == "bin" {
        if let Some(project) = project_file(&parent) {
            let assets = parent.join("obj").join("project.assets.json");
            if real_dir(&parent.join("obj")) && regular_file(&assets) {
                return if name == "obj" {
                    found(
                        Kind::DotnetObj,
                        format!("project.assets.json, {project} beside it"),
                    )
                } else {
                    found(
                        Kind::DotnetBin,
                        format!("{project} beside it, obj/project.assets.json"),
                    )
                };
            }
        }
    }
    if starts_with(&dir.join("CMakeCache.txt"), CMAKE_CACHE_HEADER) {
        return found(Kind::Cmake, "CMakeCache.txt".to_string());
    }
    if is_venv_config(&dir.join("pyvenv.cfg")) {
        return found(Kind::PythonVenv, "pyvenv.cfg".to_string());
    }
    None
}

/// The name of an MSBuild project file in `dir` (the first in name order).
fn project_file(dir: &Path) -> Option<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            [".csproj", ".fsproj", ".vbproj"].iter().any(|ext| {
                name.len() > ext.len()
                    && name
                        .get(name.len() - ext.len()..)
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
            })
        })
        .filter(|name| regular_file(&dir.join(name)))
        .collect();
    names.sort();
    names.into_iter().next()
}

/// A `pyvenv.cfg`: a regular file with a `home` key, which `venv` and
/// `virtualenv` always write.
fn is_venv_config(path: &Path) -> bool {
    head(path, 4096).is_some_and(|bytes| {
        String::from_utf8_lossy(&bytes).lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("home"))
        })
    })
}

/// Does the regular file at `path` begin with `prefix`?
fn starts_with(path: &Path, prefix: &[u8]) -> bool {
    head(path, prefix.len() as u64).is_some_and(|bytes| bytes == prefix)
}

/// Up to `most` leading bytes of the regular file at `path`.
fn head(path: &Path, most: u64) -> Option<Vec<u8>> {
    if !regular_file(path) {
        return None;
    }
    let mut bytes = Vec::new();
    checkpoint_fs::wait_limit::bounded(|| std::fs::File::open(path))
        .ok()?
        .take(most)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

/// The real subdirectories of `rel`, sorted, as relative paths.
fn real_subdirectories(tree: &Path, rel: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(tree.join(rel)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .map(|name| format!("{rel}/{name}"))
        .filter(|child| safe_relative(child) && real_dir(&tree.join(child)))
        .collect();
    out.sort();
    out
}

/// Does `dir` hold a `.git` (in any letter case)?
fn holds_repository(dir: &Path) -> bool {
    git::vcs_entry_at(dir, &[".git"]).is_some()
}

/// Every directory from the tree's root down to `rel` is a real one.
fn real_chain(tree: &Path, rel: &str) -> bool {
    let mut at = tree.to_path_buf();
    rel.split('/').all(|part| {
        at.push(part);
        real_dir(&at)
    })
}

fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_dir() && !reparse_point(&meta))
}

fn regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.file_type().is_file() && !reparse_point(&meta))
}

/// A link, a junction, or any other reparse point (Windows).
#[cfg(windows)]
fn reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn reparse_point(meta: &std::fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(test)]
#[path = "detect_tests.rs"]
mod tests;
