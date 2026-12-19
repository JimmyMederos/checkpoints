//! Could `git checkout` write anything other than the raw blob bytes?
//!
//! `ws new` writes a commit's blobs verbatim. That equals what `git
//! checkout` writes only when no checkout-time conversion applies: no smudge
//! filter (LFS included), no `ident` expansion, no working-tree encoding, no
//! LF-to-CRLF conversion, symlinks written as links, no sparse checkout, no
//! submodule recursion. The attributes themselves are asked of git (`git
//! check-attr`, see `create::AttrCheck`); this module judges git's answers
//! ([`checked_reason`]) and the configuration as `git config -l -z` reports it
//! ([`parse_git_config`]). A false alarm costs time, a miss would cost bytes.
//!
//! What counts as harmless, so the common pinning rules (`* text=auto`,
//! `*.md text eol=lf`, `*.png binary`) keep the fast path on a platform whose
//! native line ending is LF:
//!
//! - `text`, `text=auto`, unset `text`, `crlf`, unset `crlf`, `crlf=input`,
//!   `eol=lf`: on checkout these convert only towards CRLF, and only when the
//!   output line ending is CRLF, which needs `eol=crlf` or `core.eol=crlf`
//!   (each of which is a reason to fall back), or `core.autocrlf=true`.
//! - `core.autocrlf=true` is judged path by path, as Git's `convert.c` does:
//!   it acts only on a path whose own attributes leave its line endings
//!   undecided. A path whose `text` (or, without one, `crlf`) is unset, or
//!   `crlf=input`, is written as it is, and so is one with `eol=lf`. Every
//!   other path, those with no attribute at all included, is converted, so it
//!   is a reason.
//! - anything unset or unspecified.
//!
//! Every other value of `filter`, `ident`, `working-tree-encoding`, `eol`,
//! `text` or `crlf` is a reason.
//!
//! On Windows the native line ending is CRLF. There `text`, `text=auto` and
//! `crlf` convert unless the same path has `eol=lf`, or `core.eol=lf` or
//! `core.autocrlf=input` says otherwise. Two things are judged otherwise too:
//!
//! - Git for Windows comes with `core.autocrlf=true` in its system
//!   configuration, which a repository overrides with its own. So the last
//!   value counts, as for Git. (Elsewhere a `true` anywhere is a reason: the
//!   question is put to the project, whose `config.worktree` a new worktree
//!   does not read. Only a recycle asks on Windows, and it asks the very tree
//!   it writes in as well.)
//! - `core.symlinks=false` is what `git init` writes there, so it says nothing
//!   by itself. A commit with a symbolic link is a reason, whatever it says.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use checkpoint_gitread::MODE_LINK;

use super::{git_run, new_hex, GitTree};
use crate::git::{self, PreviewScratch};

/// Why the fast path is off, in words for the output.
pub type Reason = String;

/// The configuration facts that matter, read from `git config -l -z`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckoutConfig {
    /// `core.autocrlf` is true somewhere (or holds a value not understood).
    pub autocrlf: Option<Reason>,
    /// `core.eol = crlf` somewhere (or a value not understood), or that is
    /// the native line ending and nothing says another one.
    pub eol_crlf: bool,
    /// Some other setting that changes what a checkout writes.
    pub other: Option<Reason>,
}

fn truthy(value: Option<&str>) -> Option<bool> {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        // `key` alone (no `=`) is true in git config.
        None => Some(true),
        Some(v) => match v.as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" | "" => Some(false),
            _ => None,
        },
    }
}

/// Parse `git config -l -z` output: entries end in NUL, each `name` LF
/// `value` (or a bare `name`, a boolean true). Unambiguous: a name holds no
/// LF and a value is read whole, `=` included (review 2, finding 3: the
/// line form `name=value` of `git var -l` cut `includeIf.onbranch:a=*.path`
/// at its first `=`).
///
/// The configuration is the one the PROJECT sees. The new
/// worktree has another git directory and another branch, so a conditional
/// include that could apply to one and not the other (`onbranch:`, a
/// `gitdir:` pattern that is not a plain directory prefix outside the common
/// directory, any condition this does not know) is a reason; so is
/// `attr.tree` (attributes read from another tree).
pub fn parse_git_config(text: &str, common_dir: &std::path::Path) -> CheckoutConfig {
    parse_git_config_for(text, common_dir, cfg!(windows))
}

/// [`parse_git_config`] with the platform as an argument, so each is tested on
/// every one.
fn parse_git_config_for(text: &str, common_dir: &std::path::Path, windows: bool) -> CheckoutConfig {
    let mut config = CheckoutConfig {
        eol_crlf: windows,
        ..CheckoutConfig::default()
    };
    // `core.autocrlf=input`: nothing becomes CRLF, whatever `core.eol` says.
    let mut input = false;
    for entry in text.split('\0').filter(|e| !e.is_empty()) {
        let (key, value) = match entry.split_once('\n') {
            Some((k, v)) => (k, Some(v)),
            None => (entry, None),
        };
        let lower = key.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("includeif.") {
            let Some(condition) = rest.strip_suffix(".path") else {
                config.other = Some(format!(
                    "the configuration has a conditional include key this check does not \
                     read ({key})"
                ));
                continue;
            };
            {
                // The condition keeps its case in the original key.
                let original = &key["includeif.".len()..key.len() - ".path".len()];
                if !include_is_worktree_neutral(original, condition, common_dir) {
                    config.other = Some(format!(
                        "the configuration has a conditional include ({key}) that may apply \
                         to the new worktree and not to the project, or the other way round"
                    ));
                }
            }
            continue;
        }
        match lower.as_str() {
            "attr.tree" => {
                config.other =
                    Some("attr.tree is set, so git reads attributes from another tree".to_string());
            }
            "core.autocrlf" => {
                if windows {
                    config.autocrlf = None;
                }
                input = value.is_some_and(|v| v.trim().eq_ignore_ascii_case("input"));
                if input {
                    continue;
                }
                match truthy(value) {
                    Some(false) => {}
                    Some(true) => {
                        config.autocrlf = Some(
                            "core.autocrlf is true, so git converts line endings to CRLF on \
                             checkout"
                                .to_string(),
                        )
                    }
                    None => {
                        config.autocrlf = Some(format!(
                            "core.autocrlf has a value this check does not understand ({:?})",
                            value.unwrap_or("")
                        ))
                    }
                }
            }
            "core.eol" => {
                let v = value.unwrap_or("").trim().to_ascii_lowercase();
                let native = matches!(v.as_str(), "native" | "");
                if windows {
                    config.eol_crlf = native || v != "lf";
                } else if !native && v != "lf" {
                    config.eol_crlf = true;
                }
            }
            "core.symlinks" if !windows => {
                if truthy(value) != Some(true) {
                    config.other = Some(
                        "core.symlinks is false, so git writes symbolic links as plain files"
                            .to_string(),
                    );
                }
            }
            "core.sparsecheckout" => {
                if truthy(value) != Some(false) {
                    config.other = Some("sparse checkout is on (core.sparseCheckout)".to_string());
                }
            }
            "submodule.recurse" if truthy(value) != Some(false) => {
                config.other = Some(
                    "submodule.recurse is on, so git would check out submodules too".to_string(),
                );
            }
            _ => {}
        }
    }
    if windows && input {
        config.eol_crlf = false;
    }
    config
}

/// Whether an `includeIf.<condition>.path` applies alike to the project and
/// to a new linked worktree of the same repository: `hasconfig:` (the same
/// configuration), or a `gitdir:` / `gitdir/i:` plain absolute directory
/// prefix (ending in `/`, no glob, `~/` allowed) that does not lie inside the
/// common directory (every git directory of the repository is the common
/// directory or below it).
fn include_is_worktree_neutral(original: &str, lower: &str, common_dir: &std::path::Path) -> bool {
    if lower.starts_with("hasconfig:") {
        return true;
    }
    let pattern = if let Some(p) = lower.strip_prefix("gitdir/i:") {
        p
    } else if lower.starts_with("gitdir:") {
        &original["gitdir:".len()..]
    } else {
        return false;
    };
    if !pattern.ends_with('/') || pattern.contains(['*', '?', '[', '\\']) {
        return false;
    }
    let expanded = match pattern.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => std::path::Path::new(&home).join(rest),
            None => return false,
        },
        None if pattern.starts_with('/') => std::path::PathBuf::from(pattern),
        None => return false,
    };
    let common = checkpoint_fs::ntfs::canonicalize_plain(common_dir)
        .unwrap_or_else(|_| common_dir.to_path_buf());
    let lower_common = common.to_string_lossy().to_ascii_lowercase();
    let lower_pattern = expanded.to_string_lossy().to_ascii_lowercase();
    !(expanded.starts_with(&common) || lower_pattern.starts_with(&lower_common))
}

const TO_CRLF: &str = if cfg!(windows) {
    "converts to CRLF, the line ending of Windows (`core.eol=lf`, or `eol=lf` beside the \
     attribute, keeps it as it is)"
} else {
    "converts to CRLF because core.eol is crlf"
};

/// Why this attribute token could make checkout write something other than
/// the blob, given the configuration; `None` when it cannot.
fn token_reason(token: &str, eol_crlf: bool) -> Option<Reason> {
    if token.starts_with('-') || token.starts_with('!') {
        // Unset or unspecified: never a conversion (`-text` turns
        // conversion off).
        return None;
    }
    let (name, value) = match token.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (token, None),
    };
    let says = |why: &str| Some(format!("attribute `{token}` {why}"));
    match name {
        "filter" => says("runs a filter driver on checkout"),
        "ident" => says("expands $Id$ on checkout"),
        "working-tree-encoding" => says("re-encodes the file on checkout"),
        "eol" => match value {
            Some("lf") => None,
            _ => says("can write CRLF line endings"),
        },
        "text" => match value {
            None | Some("auto") if !eol_crlf => None,
            None | Some("auto") => says(TO_CRLF),
            Some(_) => says("has a value this check does not understand"),
        },
        "crlf" => match value {
            None if !eol_crlf => None,
            Some("input") => None,
            None => says(TO_CRLF),
            Some(_) => says("has a value this check does not understand"),
        },
        _ => None,
    }
}

/// Why an attribute as `git check-attr` reports it for one path (`attr`,
/// and `value`: `unspecified`, `set`, `unset` or the value) makes checkout
/// write something other than the blob, given `core.eol`; `None` when it
/// cannot.
pub fn checked_reason(attr: &str, value: &str, eol_crlf: bool) -> Option<Reason> {
    let token = match value {
        "unspecified" | "unset" => return None,
        "set" => attr.to_string(),
        other => format!("{attr}={other}"),
    };
    token_reason(&token, eol_crlf)
}

/// Why a `git checkout` of `tree` could write something other than the raw
/// blobs, or `None`. The configuration comes from `git config -l -z` (see
/// [`parse_git_config`]); the attributes from git itself ([`AttrCheck`]:
/// `git check-attr` over every path of the tree). A preview uses `--source`
/// on Git 2.40 and newer, or a private system-temp index on older Git.
/// Git judges every attribute source (the tree's `.gitattributes` files,
/// `info/attributes`, global and system files, macros) in either case (H145).
pub(crate) fn checkout_transforms(
    project: &Path,
    common_dir: &Path,
    tree: &GitTree,
    attrs_asked: Option<AttrCheck>,
) -> Option<String> {
    if std::env::var_os("GIT_ATTR_SOURCE").is_some() {
        return Some("GIT_ATTR_SOURCE is set".to_string());
    }
    let config = match git_run(project, &["config", "-l", "-z", "--includes"]) {
        Ok(out) => parse_git_config(&String::from_utf8_lossy(&out), common_dir),
        Err(err) => {
            return Some(format!(
                "git's configuration could not be read ({})",
                err.reason()
            ))
        }
    };
    if let Some(why) = config.other.clone() {
        return Some(why);
    }
    if cfg!(windows) {
        if let Some(row) = tree.rows.iter().find(|row| row.mode == MODE_LINK) {
            return Some(format!(
                "{} is a symbolic link, which is Git's to write on Windows",
                row.path
            ));
        }
    }
    for (path, _, mode) in &tree.attributes {
        if *mode == MODE_LINK {
            return Some(format!("{path} is a symbolic link"));
        }
    }
    let Some(check) = attrs_asked else {
        return Some("git was not asked about the attributes".to_string());
    };
    match check.answer(tree) {
        Ok(answers) => {
            let autocrlf = config.autocrlf.as_deref().and_then(|why| {
                let paths = tree.rows.iter().filter(|row| row.mode != MODE_LINK);
                autocrlf_reason(&answers, paths.map(|row| row.path.as_str()), why)
            });
            autocrlf.or_else(|| first_reason(&answers, config.eol_crlf))
        }
        Err(why) => Some(format!("git could not report the attributes ({why})")),
    }
}

/// With `core.autocrlf=true` (`why` says where it comes from), the first of
/// `paths` that Git converts to CRLF on checkout. As in Git's `convert.c`:
/// the path's `text` attribute decides, or its `crlf` when `text` is
/// unspecified; unset is binary and `crlf=input` writes LF. Otherwise `eol=lf`
/// writes LF. Only a path that all of them leave undecided takes
/// `core.autocrlf`, and then it is converted (`text` and `text=auto` without
/// `eol=lf` are too: `core.autocrlf=true` makes their line ending CRLF).
fn autocrlf_reason<'a>(
    answers: &AttrAnswers,
    paths: impl Iterator<Item = &'a str>,
    why: &str,
) -> Option<Reason> {
    let mut said: HashMap<&str, [Option<&str>; 3]> = HashMap::new();
    for (path, attr, value) in answers {
        let slot = match attr.as_str() {
            "text" => 0,
            "crlf" => 1,
            "eol" => 2,
            _ => continue,
        };
        said.entry(path.as_str()).or_default()[slot] = Some(value.as_str());
    }
    let written_as_is = |path: &str| {
        let [text, crlf, eol] = said.get(path).copied().unwrap_or_default();
        match text.or(crlf) {
            Some("unset" | "input") => true,
            _ => eol == Some("lf"),
        }
    };
    let converted = paths.into_iter().find(|path| !written_as_is(path))?;
    Some(format!(
        "{why} ({converted} has no `eol=lf` or `-text` attribute, so git writes it with CRLF)"
    ))
}

/// The first of `answers` that is a reason. A path with `eol=lf` is written with
/// the line endings it has, so there `text` and `crlf` convert nothing.
fn first_reason(answers: &AttrAnswers, eol_crlf: bool) -> Option<Reason> {
    let lf: HashSet<&str> = answers
        .iter()
        .filter(|(_, attr, value)| attr == "eol" && value == "lf")
        .map(|(path, ..)| path.as_str())
        .collect();
    answers.iter().find_map(|(path, attr, value)| {
        let eol_crlf = eol_crlf && !lf.contains(path.as_str());
        checked_reason(attr, value, eol_crlf).map(|why| format!("{path}: {why}"))
    })
}

/// The attributes that change what a checkout writes, asked of git.
const CONVERSION_ATTRIBUTES: [&str; 6] = [
    "filter",
    "ident",
    "working-tree-encoding",
    "eol",
    "text",
    "crlf",
];

/// Every non-trivial answer (`path`, `attribute`, `value`) of `git
/// check-attr --cached` for the conversion attributes over a tree's paths.
type AttrAnswers = Vec<(String, String, String)>;
type AttrWorker = std::thread::JoinHandle<Result<(usize, AttrAnswers), String>>;

/// A background `git check-attr` over the selected tree. For an index-based
/// check the worker begins with `git read-tree`; [`Self::send_paths`] hands
/// it the paths and [`Self::answer`] waits.
pub(crate) struct AttrCheck {
    paths: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    handle: Option<AttrWorker>,
}

impl AttrCheck {
    fn start_from_tree(project: &Path, tree_hex: String) -> AttrCheck {
        let (tx, rx) = std::sync::mpsc::channel();
        let project = project.to_path_buf();
        let handle = std::thread::spawn(move || {
            let source = format!("--source={tree_hex}");
            let mut args = vec!["check-attr", &source, "--stdin", "-z"];
            args.extend(CONVERSION_ATTRIBUTES);
            let input = rx.recv().map_err(|_| "no paths were given".to_string())?;
            let out = crate::git::run_raw(
                &project,
                &[],
                &[("GIT_NO_LAZY_FETCH", std::ffi::OsStr::new("1"))],
                None,
                Some(input),
                &args,
            )
            .map_err(|err| err.reason())?;
            if out.code != 0 {
                return Err(out.stderr);
            }
            Self::parse_answers(&out.stdout)
        });
        AttrCheck {
            paths: Some(tx),
            handle: Some(handle),
        }
    }

    pub(crate) fn start_preview(
        project: &Path,
        protected: &[&Path],
        tree_hex: String,
    ) -> AttrCheck {
        if git::version(project).is_some_and(|version| version >= (2, 40)) {
            return Self::start_from_tree(project, tree_hex);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let project = project.to_path_buf();
        let protected: Vec<PathBuf> = protected.iter().map(|path| path.to_path_buf()).collect();
        let handle = std::thread::spawn(move || {
            let paths: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
            let scratch = PreviewScratch::new(&project, &paths)?;
            Self::check_index(&project, &scratch.path().join("index"), &tree_hex, rx, true)
        });
        AttrCheck {
            paths: Some(tx),
            handle: Some(handle),
        }
    }

    pub(crate) fn start(project: &Path, store: &Path, tree_hex: String) -> AttrCheck {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let project = project.to_path_buf();
        let store = store.to_path_buf();
        let handle = std::thread::spawn(move || {
            let tmp = store.join("tmp");
            std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
            let index = tmp.join(format!(
                "wsnew-index-{:x}-{}.tmp",
                std::process::id(),
                new_hex(8).map_err(|e| e.message)?
            ));
            let result = Self::check_index(&project, &index, &tree_hex, rx, false);
            for left in [&index, &index.with_extension("tmp.lock")] {
                let _ = checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(left));
            }
            result
        });
        AttrCheck {
            paths: Some(tx),
            handle: Some(handle),
        }
    }

    fn check_index(
        project: &Path,
        index: &Path,
        tree: &str,
        paths: std::sync::mpsc::Receiver<Vec<u8>>,
        preview: bool,
    ) -> Result<(usize, AttrAnswers), String> {
        let run = if preview {
            git::run_preview_on_index
        } else {
            git::run_on_index
        };
        run(project, index, None, &["read-tree", tree]).map_err(|err| err.reason())?;
        let input = paths
            .recv()
            .map_err(|_| "no paths were given".to_string())?;
        let mut args = vec!["check-attr", "--cached", "--stdin", "-z"];
        args.extend(CONVERSION_ATTRIBUTES);
        let out = run(project, index, Some(input), &args).map_err(|err| err.reason())?;
        Self::parse_answers(&out)
    }

    fn parse_answers(out: &[u8]) -> Result<(usize, AttrAnswers), String> {
        let mut fields = out.split(|b| *b == 0);
        let mut seen = 0;
        let mut answers = Vec::new();
        while let Some(path) = fields.next() {
            if path.is_empty() {
                break;
            }
            let (Some(attr), Some(value)) = (fields.next(), fields.next()) else {
                return Err("its output does not parse".to_string());
            };
            seen += 1;
            // `unset` is kept: under `core.autocrlf=true` an unset `text`
            // is what leaves a path as it is.
            if value != b"unspecified" {
                answers.push((
                    String::from_utf8_lossy(path).into_owned(),
                    String::from_utf8_lossy(attr).into_owned(),
                    String::from_utf8_lossy(value).into_owned(),
                ));
            }
        }
        Ok((seen, answers))
    }

    pub(crate) fn send_paths(&mut self, tree: &GitTree) {
        let mut input = Vec::with_capacity(tree.rows.len() * 48);
        for path in tree.rows.iter().map(|r| &r.path).chain(&tree.gitlinks) {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        if let Some(tx) = self.paths.take() {
            let _ = tx.send(input);
        }
    }

    fn answer(mut self, tree: &GitTree) -> Result<AttrAnswers, String> {
        drop(self.paths.take());
        let (seen, answers) = self
            .handle
            .take()
            .expect("the check owns its worker")
            .join()
            .map_err(|_| "the attribute check panicked".to_string())??;
        let want = (tree.rows.len() + tree.gitlinks.len()) * CONVERSION_ATTRIBUTES.len();
        if seen != want {
            return Err(format!("it answered {seen} of {want} questions"));
        }
        Ok(answers)
    }
}

impl Drop for AttrCheck {
    fn drop(&mut self) {
        drop(self.paths.take());
        if let Some(handle) = self.handle.take() {
            // Wait for private scratch cleanup even when a plan returns early.
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines `name=value` as `git config -l -z` would print them, as every
    /// platform but Windows judges them.
    fn parse_git_var_t(text: &str) -> CheckoutConfig {
        parse_lines(text, false)
    }

    fn parse_lines(text: &str, windows: bool) -> CheckoutConfig {
        let z: String = text
            .lines()
            .map(|l| match l.split_once('=') {
                Some((k, v)) => format!("{k}\n{v}\0"),
                None => format!("{l}\0"),
            })
            .collect();
        parse_git_config_for(&z, Path::new("/nonexistent/repo/.git"), windows)
    }

    /// Git for Windows has `core.autocrlf=true` in its system configuration,
    /// and CRLF as its native line ending.
    #[test]
    fn on_windows_the_last_value_counts_and_the_native_line_ending_is_crlf() {
        let judged = |text| {
            let c = parse_lines(text, true);
            assert_eq!(c.other, None, "{text}");
            (c.autocrlf.is_some(), c.eol_crlf)
        };
        for (text, autocrlf, crlf) in [
            ("core.symlinks=false", false, true),
            ("core.autocrlf=true", true, true),
            ("core.autocrlf=true\ncore.autocrlf=false", false, true),
            ("core.autocrlf=false\ncore.autocrlf=true", true, true),
            ("core.autocrlf=true\ncore.autocrlf=input", false, false),
            ("core.autocrlf=input\ncore.autocrlf=false", false, true),
            ("core.autocrlf=input\ncore.eol=crlf", false, false),
            ("core.eol=lf", false, false),
            ("core.eol=crlf\ncore.eol=lf", false, false),
            ("core.eol=lf\ncore.eol=native", false, true),
            ("core.eol=lf\ncore.eol=odd", false, true),
        ] {
            assert_eq!(judged(text), (autocrlf, crlf), "{text}");
        }
        assert!(parse_lines("core.sparsecheckout=true", true)
            .other
            .is_some());
        assert!(parse_lines("core.autocrlf=odd", true).autocrlf.is_some());
        // Elsewhere any `true` is a reason, and LF is native.
        let c = parse_git_var_t("core.autocrlf=true\ncore.autocrlf=false");
        assert!(c.autocrlf.is_some() && !c.eol_crlf);
    }

    #[test]
    fn a_path_with_eol_lf_is_not_converted_by_its_other_attributes() {
        let answers = |rows: &[(&str, &str, &str)]| -> AttrAnswers {
            let own =
                |(a, b, c): &(&str, &str, &str)| (a.to_string(), b.to_string(), c.to_string());
            rows.iter().map(own).collect()
        };
        let pinned = answers(&[
            ("a", "eol", "lf"),
            ("a", "text", "auto"),
            ("b", "eol", "lf"),
            ("b", "crlf", "set"),
        ]);
        assert_eq!(first_reason(&pinned, true), None);
        // Only for its own path, and only for the line endings.
        let other = answers(&[("a", "eol", "lf"), ("b", "text", "auto")]);
        assert!(first_reason(&other, true).unwrap().starts_with("b: "));
        assert_eq!(first_reason(&other, false), None);
        let filter = answers(&[("a", "eol", "lf"), ("a", "filter", "lfs")]);
        assert!(first_reason(&filter, true).is_some());
    }

    /// `core.autocrlf=true` acts only on a path its attributes leave
    /// undecided, as in Git's `convert.c`.
    #[test]
    fn autocrlf_true_is_judged_path_by_path() {
        let answers = |rows: &[(&str, &str, &str)]| -> AttrAnswers {
            let own =
                |(a, b, c): &(&str, &str, &str)| (a.to_string(), b.to_string(), c.to_string());
            rows.iter().map(own).collect()
        };
        let why = "core.autocrlf is true";
        let judged = |rows: &[(&str, &str, &str)], paths: &[&str]| {
            autocrlf_reason(&answers(rows), paths.iter().copied(), why)
        };
        // No attributes at all: every text file is converted.
        let none = judged(&[], &["a.rs"]).expect("a path with no attribute is converted");
        assert!(none.starts_with(why) && none.contains("a.rs"), "{none}");
        // `* text=auto eol=lf`, with a binary and an unset text beside it.
        let pinned = [
            ("a.rs", "text", "auto"),
            ("a.rs", "eol", "lf"),
            ("b.png", "text", "unset"),
            ("c.txt", "crlf", "unset"),
            ("d.txt", "crlf", "input"),
            ("e.txt", "eol", "lf"),
        ];
        let all = ["a.rs", "b.png", "c.txt", "d.txt", "e.txt"];
        assert_eq!(judged(&pinned, &all), None);
        // One path the attributes leave undecided is enough.
        let one = judged(&pinned, &["a.rs", "f.txt"]).unwrap();
        assert!(one.contains("f.txt"), "{one}");
        // `text` set, or `text=auto`, without `eol=lf` takes CRLF from it.
        assert!(judged(&[("t", "text", "set")], &["t"]).is_some());
        assert!(judged(&[("t", "text", "auto")], &["t"]).is_some());
        // `text` decides before `crlf`: set text with crlf=input converts.
        let both = [("t", "text", "set"), ("t", "crlf", "input")];
        assert!(judged(&both, &["t"]).is_some());
        // An unset text is binary whatever `eol` says; `eol=crlf` is not LF.
        assert_eq!(
            judged(&[("t", "text", "unset"), ("t", "eol", "crlf")], &["t"]),
            None
        );
        assert!(judged(&[("t", "eol", "crlf")], &["t"]).is_some());
        // Unset answers are no reason by themselves elsewhere.
        assert_eq!(
            first_reason(&answers(&[("t", "text", "unset")]), true),
            None
        );
    }

    #[test]
    fn a_condition_with_an_equals_sign_is_still_a_condition() {
        let z = "includeif.onbranch:agent=*.path\n/inc\0";
        let c = parse_git_config(z, Path::new("/nonexistent/repo/.git"));
        assert!(c.other.is_some());
        let c = parse_git_config(
            "includeif.gitdir:/x/.where\n/inc\0",
            std::path::Path::new("/r"),
        );
        assert!(c.other.is_some(), "an include key that is not .path");
    }

    #[test]
    fn conditional_includes_that_may_differ_are_reasons() {
        for key in [
            "includeif.onbranch:agent-*.path=/x",
            "includeIf.gitdir:**/worktrees/**.path=/x",
            "includeif.gitdir:/nonexistent/repo/.git/worktrees/.path=/x",
            "includeif.gitdir:relative/.path=/x",
            "includeif.gitdir:/abs/no-slash.path=/x",
            "includeif.weird:thing.path=/x",
            "attr.tree=HEAD",
        ] {
            assert!(parse_git_var_t(key).other.is_some(), "{key}");
        }
        for key in [
            "includeif.gitdir:/home/someone/src/.path=/x",
            "includeif.gitdir/i:/HOME/someone/SRC/.path=/x",
            "includeif.hasconfig:remote.*.url:https://x/**.path=/x",
        ] {
            assert!(parse_git_var_t(key).other.is_none(), "{key}");
        }
    }

    #[test]
    fn check_attr_answers() {
        assert_eq!(checked_reason("text", "auto", false), None);
        assert_eq!(checked_reason("text", "set", false), None);
        assert_eq!(checked_reason("eol", "lf", false), None);
        assert_eq!(checked_reason("filter", "unspecified", false), None);
        assert_eq!(checked_reason("crlf", "input", false), None);
        assert!(checked_reason("eol", "crlf", false).is_some());
        assert!(checked_reason("filter", "lfs", false).is_some());
        assert!(checked_reason("ident", "set", false).is_some());
        assert!(checked_reason("working-tree-encoding", "UTF-16", false).is_some());
        assert!(checked_reason("text", "auto", true).is_some());
        assert!(checked_reason("text", "unset", true).is_none());
    }

    #[test]
    fn git_var_settings() {
        let c = parse_git_var_t(
            "filter.lfs.smudge=git-lfs smudge -- %f\ncore.autocrlf=input\ncore.eol=lf\n\
             GIT_ATTR_SYSTEM=/etc/gitattributes\nGIT_ATTR_GLOBAL=/h/.config/git/attributes\n",
        );
        assert_eq!(c.autocrlf, None);
        assert!(!c.eol_crlf);
        assert_eq!(c.other, None);
        assert!(parse_git_var_t("core.autocrlf=true\n").autocrlf.is_some());
        assert!(parse_git_var_t("core.autocrlf\n").autocrlf.is_some());
        assert!(parse_git_var_t("core.autocrlf=maybe\n").autocrlf.is_some());
        assert!(parse_git_var_t("core.autocrlf=false\n").autocrlf.is_none());
        assert!(parse_git_var_t("core.eol=crlf\n").eol_crlf);
        assert!(parse_git_var_t("core.symlinks=false\n").other.is_some());
        assert!(parse_git_var_t("core.symlinks=true\n").other.is_none());
        assert!(parse_git_var_t("core.sparsecheckout=true\n")
            .other
            .is_some());
        assert!(parse_git_var_t("submodule.recurse=true\n").other.is_some());
        // A global filter definition alone converts nothing.
        assert_eq!(
            parse_git_var_t("filter.lfs.process=git-lfs filter-process\n"),
            CheckoutConfig::default()
        );
    }
}
