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
//! - it carries a toolchain fingerprint, itself a regular file ([`Kind`]),
//!   read through the held tree without following links;
//! - neither it nor anything below it is version-control metadata as H2
//!   tells it (`.git`, `.jj`, `.sl`, `.hg`, ..., a workspace marker, a bare
//!   repository, a Checkpoints store): a repository's working files are
//!   never build output, whatever marks the directory.
//!
//! Each root becomes an ANCHORED pattern (`/src/Foo/obj`), so the matching of
//! a `.ckptignore` applies unchanged. Nested roots count (a monorepo's
//! `packages/*/node_modules`); nothing below a repository, and nothing below
//! a root already found, is looked for. When git cannot answer, the budget
//! runs out or a directory cannot be read, that directory is not detected:
//! it is then project data, which saves more than needed but never frees
//! anything unsaved.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use checkpoint_fs::PlatformRootedDir;

use crate::git;
use crate::observe::{is_metadata_name, is_repository_listing};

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
    /// The tool that made it compares what is in it with its sources and
    /// settings before it uses it: Cargo's `target/`, by the tag that Cargo
    /// writes. The tag alone does not say so: `uv` environments and Meson
    /// builds have one too.
    pub checked_again: bool,
}

impl DetectedRoot {
    /// The anchored `.ckptignore` pattern.
    pub fn pattern(&self) -> String {
        format!("/{}", self.path)
    }
}

/// The CACHEDIR.TAG signature (<https://bford.info/cachedir/>).
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// What the tag says when Cargo wrote it, within its first [`TAG_MOST`] bytes.
const CARGO_TAG: &[u8] = b"created by cargo";
const TAG_MOST: u64 = 512;
/// The first line CMake writes into every `CMakeCache.txt`.
const CMAKE_CACHE_HEADER: &[u8] = b"# This is the CMakeCache file.";
/// How much of git's listing of ignored paths is read. A tree whose
/// ignored files are listed one by one past this is not detected at all.
const LISTING_MOST: u64 = 32 * 1024 * 1024;
/// How deep below a directory git lists as ignored a fingerprint is looked
/// for (Visual Studio's CMake builds sit at `out/build/<preset>`).
const DESCENT_DEPTH: usize = 3;
/// How many directory entries, in all, detection may look at: the entries
/// of directories looked into below ignored ones, and every entry of each
/// root, scanned for a repository inside it. What is past the budget is not
/// detected, so it is saved, never freed.
const ENTRY_BUDGET: usize = 2_000_000;

/// The build output in `tree`, sorted by path. Empty when git does not
/// answer, the tree is not in a repository, or nothing qualifies.
pub fn detect(tree: &Path) -> Vec<DetectedRoot> {
    detect_within(tree, ENTRY_BUDGET)
}

/// [`detect`], looking at no more than `budget` directory entries.
fn detect_within(tree: &Path, budget: usize) -> Vec<DetectedRoot> {
    let Some(listed) = ignored_directories(tree) else {
        return Vec::new();
    };
    let Ok(rooted) = PlatformRootedDir::open(tree) else {
        return Vec::new();
    };
    let mut look = Look {
        tree,
        rooted,
        budget,
    };
    let found = look.fingerprinted(&listed);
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

/// What one directory is, to detection.
enum Candidate {
    /// Build output, with nothing of version control at or below it.
    Root(DetectedRoot),
    /// It is, or holds, version-control metadata (H2's protected names): a
    /// repository keeps its own rules, and its working files are never
    /// build output, at any depth.
    Repository,
    /// No fingerprint: what is below it may still be output.
    Plain,
    /// The budget ran out, or it could not be read: not output.
    Unknown,
}

/// One detection: the tree, held, and what is left of the budget.
struct Look<'a> {
    tree: &'a Path,
    rooted: PlatformRootedDir,
    budget: usize,
}

impl Look<'_> {
    /// The listed directories that are build output, and those found below
    /// listed ones without a fingerprint of their own.
    fn fingerprinted(&mut self, listed: &[String]) -> Vec<DetectedRoot> {
        let mut found: Vec<DetectedRoot> = Vec::new();
        for path in listed {
            if covered(&found, path) || !real_chain(self.tree, path) {
                continue;
            }
            match self.candidate(path) {
                Candidate::Root(root) => {
                    found.push(root);
                    continue;
                }
                Candidate::Plain => {}
                Candidate::Repository | Candidate::Unknown => continue,
            }
            // Everything below an ignored directory is ignored too: look a
            // few levels down, breadth first and in name order.
            let mut level = vec![path.clone()];
            for _ in 0..DESCENT_DEPTH {
                let mut next = Vec::new();
                for dir in &level {
                    for child in self.real_subdirectories(dir) {
                        if covered(&found, &child) {
                            continue;
                        }
                        match self.candidate(&child) {
                            Candidate::Root(root) => found.push(root),
                            Candidate::Plain => next.push(child),
                            Candidate::Repository | Candidate::Unknown => {}
                        }
                    }
                }
                level = next;
            }
        }
        found.sort_by(|a, b| a.path.cmp(&b.path));
        found
    }

    /// What the real directory at `rel` is. Version control first: a
    /// fingerprint on a repository, or on a directory holding one anywhere
    /// below, does not make its files output.
    fn candidate(&mut self, rel: &str) -> Candidate {
        match self.metadata_in(rel, false) {
            Some(true) => return Candidate::Repository,
            Some(false) => {}
            None => return Candidate::Unknown,
        }
        let Some(root) = self.fingerprint(rel) else {
            return Candidate::Plain;
        };
        match self.metadata_in(rel, true) {
            Some(false) => Candidate::Root(root),
            Some(true) => Candidate::Repository,
            None => Candidate::Unknown,
        }
    }

    /// Does the directory at `rel` hold version-control metadata, among its
    /// own entries or, with `deep`, anywhere below? Metadata is what H2
    /// protects, by H2's own tests: a metadata name (`.git`, `.jj`, a
    /// workspace marker, ...), or a directory laid out as a bare repository
    /// or a Checkpoints store. `None`: it could not be read, or the budget
    /// ran out. Every directory opened and every entry read is spent from
    /// the budget, an empty directory included. Links, junctions and other
    /// reparse points are not followed.
    fn metadata_in(&mut self, rel: &str, deep: bool) -> Option<bool> {
        let mut pending = vec![self.tree.join(rel)];
        while let Some(dir) = pending.pop() {
            self.budget = self.budget.checked_sub(1)?;
            let mut names: Vec<(String, bool)> = Vec::new();
            for entry in std::fs::read_dir(&dir).ok()? {
                let entry = entry.ok()?;
                self.budget = self.budget.checked_sub(1)?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_metadata_name(&name) {
                    return Some(true);
                }
                let is_dir = entry.file_type().ok()?.is_dir();
                if deep && is_dir && real_dir(&entry.path()) {
                    pending.push(entry.path());
                }
                names.push((name, is_dir));
            }
            if is_repository_listing(&names) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// The real subdirectories of `rel`, sorted, as relative paths.
    fn real_subdirectories(&mut self, rel: &str) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.tree.join(rel)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let Some(left) = self.budget.checked_sub(1) else {
                break;
            };
            self.budget = left;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let child = format!("{rel}/{name}");
            if safe_relative(&child) && real_dir(&self.tree.join(&child)) {
                out.push(child);
            }
        }
        out.sort();
        out
    }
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

/// Only roots git itself says it ignores survive (`git check-ignore`, asked
/// about `<root>/`). A directory listed only because every file in it is
/// ignored is not ignored itself, and neither is one holding a tracked file.
/// A rule that ignores the directory's contents (`target/*`, or a `*` in its
/// own `.gitignore`, which `venv` writes) also confirms it: then git ignores
/// every new file there as well.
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
    let ignored: HashSet<&[u8]> = out.stdout.split(|byte| *byte == 0).collect();
    found
        .into_iter()
        .filter(|root| {
            let mut want = root.path.as_bytes().to_vec();
            want.push(b'/');
            ignored.contains(want.as_slice())
        })
        .collect()
}

impl Look<'_> {
    /// The fingerprint of the directory at `rel`, if it has one.
    fn fingerprint(&mut self, rel: &str) -> Option<DetectedRoot> {
        let tree = self.tree;
        let (parent, name) = match rel.rsplit_once('/') {
            Some((parent, name)) => (tree.join(parent), name),
            None => (tree.to_path_buf(), rel),
        };
        let found = |kind: Kind, fingerprint: String| {
            Some(DetectedRoot {
                path: rel.to_string(),
                kind,
                fingerprint,
                checked_again: false,
            })
        };
        let inside = |file: &str| format!("{rel}/{file}");
        if let Some(tag) = self
            .head(&inside("CACHEDIR.TAG"), TAG_MOST)
            .filter(|tag| tag.starts_with(CACHEDIR_SIGNATURE))
        {
            let by_cargo = tag.windows(CARGO_TAG.len()).any(|text| text == CARGO_TAG);
            return Some(DetectedRoot {
                checked_again: by_cargo,
                ..found(Kind::CacheDir, "CACHEDIR.TAG".to_string())?
            });
        }
        if name == "node_modules" && regular_file(&parent.join("package.json")) {
            return found(Kind::Node, "package.json beside it".to_string());
        }
        if name == "obj" || name == "bin" {
            if let Some(project) = self.project_file(&parent) {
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
        if self.starts_with(&inside("CMakeCache.txt"), CMAKE_CACHE_HEADER) {
            return found(Kind::Cmake, "CMakeCache.txt".to_string());
        }
        if self.is_venv_config(&inside("pyvenv.cfg")) {
            return found(Kind::PythonVenv, "pyvenv.cfg".to_string());
        }
        None
    }

    /// A `pyvenv.cfg`: a regular file with a `home` key, which `venv` and
    /// `virtualenv` always write.
    fn is_venv_config(&self, rel: &str) -> bool {
        self.head(rel, 4096).is_some_and(|bytes| {
            String::from_utf8_lossy(&bytes).lines().any(|line| {
                line.split_once('=')
                    .is_some_and(|(key, _)| key.trim().eq_ignore_ascii_case("home"))
            })
        })
    }

    /// Does the regular file at `rel` begin with `prefix`?
    fn starts_with(&self, rel: &str, prefix: &[u8]) -> bool {
        self.head(rel, prefix.len() as u64)
            .is_some_and(|bytes| bytes == prefix)
    }

    /// The name of an MSBuild project file in `dir` (the first in name
    /// order). Every entry read is spent from the budget; when it runs out
    /// there is none.
    fn project_file(&mut self, dir: &Path) -> Option<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir).ok()? {
            self.budget = self.budget.checked_sub(1)?;
            let Ok(name) = entry.ok()?.file_name().into_string() else {
                continue;
            };
            let project = [".csproj", ".fsproj", ".vbproj"].iter().any(|ext| {
                name.len() > ext.len()
                    && name
                        .get(name.len() - ext.len()..)
                        .is_some_and(|tail| tail.eq_ignore_ascii_case(ext))
            });
            if project && regular_file(&dir.join(&name)) {
                names.push(name);
            }
        }
        names.sort();
        names.into_iter().next()
    }

    /// Up to `most` leading bytes of the regular file at `rel`, opened
    /// through the held tree: no component is followed if it is a link, and
    /// anything but a regular file (a fifo put there) is refused, not read.
    fn head(&self, rel: &str, most: u64) -> Option<Vec<u8>> {
        let file = self.rooted.open_regular_file(rel).ok()??;
        let mut bytes = Vec::new();
        file.take(most).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }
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
