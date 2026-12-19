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
//! - `core.autocrlf=true` is judged path by path: it acts only on a path
//!   whose own attributes leave its line endings undecided. Which those are
//!   is git's to say (`git ls-files --eol`, see [`crate::git_attrs`]), not
//!   `check-attr`'s, which prints `unset` for `-text` (binary) and for
//!   `text=unset` (undecided) alike. A path git calls binary (`-text`) or
//!   LF (`text eol=lf`, `text=auto eol=lf`) is written as it is; every other
//!   path, those with no attribute at all included, is converted, so it is
//!   a reason.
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

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use checkpoint_gitread::MODE_LINK;

use super::{git_run, new_hex, GitTree};
use crate::git::{self, PreviewScratch};

/// Why the fast path is off, in words for the output.
pub type Reason = String;

/// The configuration facts that matter, read from `git config -l -z`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckoutConfig {
    /// `core.autocrlf` is true somewhere (on Windows: its last value is).
    /// A value git does not read as true, false or `input` is in `other`.
    pub autocrlf: Option<Reason>,
    /// `core.eol = crlf` somewhere (or a value not understood), or that is
    /// the native line ending and nothing says another one.
    pub eol_crlf: bool,
    /// Some other setting that changes what a checkout writes.
    pub other: Option<Reason>,
}

/// A boolean as git reads one, or `None` for any other spelling: git also
/// reads integers (`2` is true) and dies on the rest, and either way this
/// check does not guess. Git's config parser has already trimmed the value;
/// a quoted value keeps its spaces and git refuses it, so this does too.
fn truthy(value: Option<&str>) -> Option<bool> {
    match value.map(str::to_ascii_lowercase) {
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
        if let Some(name) = crate::git_attrs::ambiguous_filter_driver(key) {
            config.other = Some(format!(
                "a filter driver is named `{name}`, which `git check-attr` cannot tell from no \
                 filter ({key})"
            ));
            continue;
        }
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
                input = value.is_some_and(|v| v.eq_ignore_ascii_case("input"));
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
                    // Not on Windows either, whatever comes later: git reads
                    // every value and stops at one it does not take.
                    None => {
                        config.other = Some(format!(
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
        Ok(asked) => {
            let autocrlf = config.autocrlf.as_deref().and_then(|why| {
                let paths = tree.rows.iter().filter(|row| row.mode != MODE_LINK);
                autocrlf_reason(asked.eol.as_ref(), paths.map(|row| row.path.as_str()), why)
            });
            autocrlf.or_else(|| first_reason(&asked.answers, config.eol_crlf))
        }
        Err(why) => Some(format!("git could not report the attributes ({why})")),
    }
}

/// With `core.autocrlf=true` (`why` says where it comes from), the first of
/// `paths` that Git converts to CRLF on checkout, by git's own end-of-line
/// action for each (`eol`, from `git ls-files --eol`; see
/// [`crate::git_attrs::eol_actions`]). Binary (`-text`) and LF (`text eol=lf`,
/// `text=auto eol=lf`) are written as they are. Every other action takes CRLF
/// from `core.autocrlf`: none (no attribute, or `text=unset`), `text`,
/// `text=auto`, and the `eol=crlf` ones. A path git did not list, or no
/// listing at all, is a reason too.
fn autocrlf_reason<'a>(
    eol: Option<&BTreeMap<String, String>>,
    paths: impl Iterator<Item = &'a str>,
    why: &str,
) -> Option<Reason> {
    let Some(eol) = eol else {
        return Some(format!(
            "{why}, and git was not asked how it writes each path's line endings"
        ));
    };
    let mut paths = paths;
    let converted = paths.find(|path| {
        !matches!(
            eol.get(*path).map(String::as_str),
            Some("-text" | "text eol=lf" | "text=auto eol=lf")
        )
    })?;
    Some(match eol.get(converted) {
        Some(_) => format!(
            "{why} ({converted} has no `-text` or `eol=lf` attribute, so git writes it with CRLF)"
        ),
        None => format!("{why} (git did not say how it writes {converted})"),
    })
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

/// What the attribute worker learnt: how many answers `check-attr` gave,
/// the non-trivial ones, and git's end-of-line action per path when
/// `core.autocrlf` may be true ([`autocrlf_may_be_true`]).
struct Asked {
    seen: usize,
    answers: AttrAnswers,
    eol: Option<BTreeMap<String, String>>,
}

type AttrWorker = std::thread::JoinHandle<Result<Asked, String>>;

/// Whether `core.autocrlf` may be true in `project`: any value but one git
/// reads as false, or `input`. Yes when git does not answer plainly, which
/// costs one more git run and never a byte.
fn autocrlf_may_be_true(project: &Path) -> bool {
    let asked = git::run_raw(
        project,
        &[],
        &[],
        None,
        None,
        &["config", "--get-all", "core.autocrlf"],
    );
    match asked {
        Ok(out) if out.code == 1 && out.stdout.is_empty() => false,
        Ok(out) if out.code == 0 => !String::from_utf8_lossy(&out.stdout).lines().all(|value| {
            // A bare `core.autocrlf` prints as an empty line, and is true.
            !value.is_empty()
                && (value.eq_ignore_ascii_case("input") || truthy(Some(value)) == Some(false))
        }),
        _ => true,
    }
}

/// git's end-of-line action for every path of the tree in `index`, from
/// `git ls-files -z --eol`. The attributes must be the tree's, not the
/// project's: git looks in the work tree before the index, so it is run
/// in, and pointed at, `empty`, a new empty folder (from inside the project
/// it would read the project's `.gitattributes`). `GIT_DIR` keeps the
/// project's repository, so its `info/attributes`, configuration and
/// attribute files count, as for `check-attr`.
fn eol_listing(
    project: &Path,
    index: &Path,
    empty: &Path,
) -> Result<BTreeMap<String, String>, String> {
    let git_dir =
        git::run(project, &["rev-parse", "--absolute-git-dir"]).map_err(|err| err.reason())?;
    let git_dir = PathBuf::from(super::git_text(git_dir));
    std::fs::create_dir(empty).map_err(|err| err.to_string())?;
    let out = git::run_raw(
        empty,
        &["core.splitIndex=false"],
        &[
            ("GIT_DIR", git_dir.as_os_str()),
            ("GIT_WORK_TREE", empty.as_os_str()),
            ("GIT_NO_LAZY_FETCH", std::ffi::OsStr::new("1")),
        ],
        Some(index),
        None,
        &["ls-files", "-z", "--eol"],
    )
    .map_err(|err| err.reason())?;
    if out.code != 0 {
        return Err(out.stderr);
    }
    Ok(crate::git_attrs::eol_actions(&out.stdout))
}

/// A background `git check-attr` over the selected tree. For an index-based
/// check the worker begins with `git read-tree`; [`Self::send_paths`] hands
/// it the paths and [`Self::answer`] waits.
pub(crate) struct AttrCheck {
    paths: Option<std::sync::mpsc::Sender<Vec<u8>>>,
    handle: Option<AttrWorker>,
}

impl AttrCheck {
    fn check_source(
        project: &Path,
        tree_hex: &str,
        paths: std::sync::mpsc::Receiver<Vec<u8>>,
    ) -> Result<Asked, String> {
        let source = format!("--source={tree_hex}");
        let mut args = vec!["check-attr", &source, "--stdin", "-z"];
        args.extend(CONVERSION_ATTRIBUTES);
        let input = paths
            .recv()
            .map_err(|_| "no paths were given".to_string())?;
        let out = crate::git::run_raw(
            project,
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
        Self::parse_answers(&out.stdout, None)
    }

    /// A preview writes nothing in the project or the store: `--source` on
    /// Git 2.40 and newer, else (or when `core.autocrlf` may be true, whose
    /// question needs an index of the tree) a private index in the system
    /// temp directory.
    pub(crate) fn start_preview(
        project: &Path,
        protected: &[&Path],
        tree_hex: String,
    ) -> AttrCheck {
        let (tx, rx) = std::sync::mpsc::channel();
        let project = project.to_path_buf();
        let protected: Vec<PathBuf> = protected.iter().map(|path| path.to_path_buf()).collect();
        let handle = std::thread::spawn(move || {
            let resolve = autocrlf_may_be_true(&project);
            if !resolve && git::version(&project).is_some_and(|version| version >= (2, 40)) {
                return Self::check_source(&project, &tree_hex, rx);
            }
            let paths: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
            let scratch = PreviewScratch::new(&project, &paths)?;
            let empty = resolve.then(|| scratch.path().join("empty"));
            let index = scratch.path().join("index");
            Self::check_index(&project, &index, empty.as_deref(), &tree_hex, rx, true)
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
            let resolve = autocrlf_may_be_true(&project);
            let tmp = store.join("tmp");
            std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
            let name = format!(
                "wsnew-index-{:x}-{}",
                std::process::id(),
                new_hex(8).map_err(|e| e.message)?
            );
            let index = tmp.join(format!("{name}.tmp"));
            let empty = resolve.then(|| tmp.join(format!("{name}.empty")));
            let result =
                Self::check_index(&project, &index, empty.as_deref(), &tree_hex, rx, false);
            for left in [&index, &index.with_extension("tmp.lock")] {
                let _ = checkpoint_fs::wait_limit::bounded(|| std::fs::remove_file(left));
            }
            if let Some(empty) = &empty {
                let _ = checkpoint_fs::wait_limit::bounded(|| std::fs::remove_dir(empty));
            }
            result
        });
        AttrCheck {
            paths: Some(tx),
            handle: Some(handle),
        }
    }

    /// `check-attr` over a private index of `tree`, and, given `empty` (a
    /// folder to make, for [`eol_listing`]), git's end-of-line actions.
    fn check_index(
        project: &Path,
        index: &Path,
        empty: Option<&Path>,
        tree: &str,
        paths: std::sync::mpsc::Receiver<Vec<u8>>,
        preview: bool,
    ) -> Result<Asked, String> {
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
        let eol = match empty {
            Some(empty) => Some(eol_listing(project, index, empty)?),
            None => None,
        };
        Self::parse_answers(&out, eol)
    }

    fn parse_answers(out: &[u8], eol: Option<BTreeMap<String, String>>) -> Result<Asked, String> {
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
            if value != b"unspecified" && value != b"unset" {
                answers.push((
                    String::from_utf8_lossy(path).into_owned(),
                    String::from_utf8_lossy(attr).into_owned(),
                    String::from_utf8_lossy(value).into_owned(),
                ));
            }
        }
        Ok(Asked { seen, answers, eol })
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

    fn answer(mut self, tree: &GitTree) -> Result<Asked, String> {
        drop(self.paths.take());
        let asked = self
            .handle
            .take()
            .expect("the check owns its worker")
            .join()
            .map_err(|_| "the attribute check panicked".to_string())??;
        let want = (tree.rows.len() + tree.gitlinks.len()) * CONVERSION_ATTRIBUTES.len();
        if asked.seen != want {
            return Err(format!("it answered {} of {want} questions", asked.seen));
        }
        Ok(asked)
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
        // A value git does not read as a boolean or `input` is never
        // guessed at, and a later value does not undo it (git stops there).
        for text in [
            "core.autocrlf=odd",
            "core.autocrlf=2",
            "core.autocrlf= true",
            "core.autocrlf=input ",
            "core.autocrlf=odd\ncore.autocrlf=false",
        ] {
            assert!(parse_lines(text, true).other.is_some(), "{text}");
            assert!(parse_lines(text, false).other.is_some(), "{text}");
        }
        // What git reads, in any case.
        for (text, autocrlf) in [
            ("core.autocrlf=TRUE", true),
            ("core.autocrlf=Yes", true),
            ("core.autocrlf=on", true),
            ("core.autocrlf=1", true),
            ("core.autocrlf=OFF", false),
            ("core.autocrlf=0", false),
            ("core.autocrlf=", false),
            ("core.autocrlf=Input", false),
        ] {
            let c = parse_lines(text, true);
            assert_eq!((c.autocrlf.is_some(), c.other), (autocrlf, None), "{text}");
        }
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

    /// `core.autocrlf=true` acts only on a path git's own end-of-line action
    /// leaves undecided (`git ls-files --eol`, the `attr/` column).
    #[test]
    fn autocrlf_true_is_judged_path_by_path() {
        let why = "core.autocrlf is true";
        let judged = |rows: &[(&str, &str)], paths: &[&str]| {
            let eol: BTreeMap<String, String> = rows
                .iter()
                .map(|(path, action)| (path.to_string(), action.to_string()))
                .collect();
            autocrlf_reason(Some(&eol), paths.iter().copied(), why)
        };
        // Binary or LF: written as they are.
        let kept = [
            ("a.rs", "text=auto eol=lf"),
            ("b.png", "-text"),
            ("c.txt", "text eol=lf"),
        ];
        assert_eq!(judged(&kept, &["a.rs", "b.png", "c.txt"]), None);
        // No attribute (or `text=unset`, which git lists the same way), `text`,
        // `text=auto` and the CRLF ones take CRLF.
        for action in [
            "",
            "text",
            "text=auto",
            "text eol=crlf",
            "text=auto eol=crlf",
        ] {
            let one = judged(&[("t", action)], &["t"]).expect(action);
            assert!(one.starts_with(why) && one.contains('t'), "{action}: {one}");
        }
        // One such path is enough, and a path git did not list is a reason.
        assert!(judged(&kept, &["a.rs", "f.txt"])
            .unwrap()
            .contains("git did not say how it writes f.txt"));
        // Without git's listing nothing is taken on trust.
        assert!(autocrlf_reason(None, ["a.rs"].into_iter(), why).is_some());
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
        // `check-attr` says `unset` for `text=unset` too: the answers it gives
        // are no reason by themselves, and `core.autocrlf` is judged by git's
        // own listing instead (see `autocrlf_true_is_judged_path_by_path`).
        let asked = AttrCheck::parse_answers(b"a\0text\0unset\0a\0eol\0lf\0", None).unwrap();
        assert_eq!(asked.seen, 2);
        assert_eq!(asked.answers, vec![("a".into(), "eol".into(), "lf".into())]);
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
        assert!(parse_git_var_t("core.autocrlf=maybe\n").other.is_some());
        // A filter driver named like a state: `filter=unset` runs it.
        for key in [
            "filter.unset.smudge",
            "filter.set.clean",
            "filter.unspecified.process",
        ] {
            assert!(
                parse_git_var_t(&format!("{key}=x\n")).other.is_some(),
                "{key}"
            );
        }
        assert!(parse_git_var_t("filter.Unset.smudge=x\n").other.is_none());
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
