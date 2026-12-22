//! Looking at the tree: the shared capture walk, plus an honest account of
//! what the walk deliberately does not enter.
//!
//! The walk is [`checkpoint_capture::observe_tree`], the one `save` and
//! `diff` use, so "what is project data" can never drift from "what a save
//! would capture": same boundary-before-ignore order, same `.ckptignore`
//! matcher, same budgets, links recorded as links and never followed.
//!
//! The walk stops at an ignored directory without listing it, which is what
//! makes it fast on a tree with a 10 GiB `target/`. A status still has to
//! say how big the ignored content is ("reclaim frees this much"), so each
//! outermost ignored path is then measured here. The measurement reads no
//! file content and reports failures as `cannot_tell`. On macOS it lists
//! and inspects names relative to held directories and checks for mounts
//! at each descent; on Windows it lists and opens names relative to held
//! directories too, so device names, trailing dots and bind links are seen
//! as they are. The same pass looks at every NAME it lists for
//! protected metadata (`.git`, `.jj`, `.sl`, a workspace marker, a Checkpoints
//! store): the walk prunes an ignored directory without listing it, so a
//! repository inside `third_party/` is invisible to it, and reclaim deletes
//! what it cannot see. They are returned in [`Walked::protected_in_ignored`].

use std::path::Path;

use checkpoint_capture::walk::{observe_tree, ObserveOptions, PrunedRow, WalkBudgets};
use checkpoint_capture::{WalkEntryKind, WalkedEntry};
use checkpoint_format::CheckpointError;
use checkpoint_fs::{EntryKind, PlatformRootedDir};

use crate::classify::{CannotTell, IgnoredRoot, Policy, TreeFile, EXTRA_PROTECTED_NAMES};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(not(windows))]
mod portable;
#[cfg(not(windows))]
use portable::measure_ignored;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::measure_ignored;

/// Everything one look at the tree found.
#[derive(Debug, Clone, Default)]
pub struct Walked {
    /// Readable, non-ignored, non-protected files and links, sorted by
    /// path: exactly the entries a save would capture.
    pub entries: Vec<WalkedEntry>,
    /// Outermost ignored paths with their measured file count and bytes.
    pub ignored_roots: Vec<IgnoredRoot>,
    /// Outermost protected paths (`.git`, `.jj`, `.sl`, the store).
    pub protected: Vec<String>,
    /// Paths that could not be read, named or classified.
    pub cannot_tell: Vec<CannotTell>,
    /// Mount points the walk did not enter (relative, sorted): another
    /// filesystem's data, shown in the tree but not part of it.
    pub mounts: Vec<String>,
    /// Linked Git worktrees below the root, which the walk did not enter: no
    /// save of this tree holds their files. Their `.git` is in `protected`.
    pub nested_worktrees: Vec<String>,
    /// Protected metadata found INSIDE an ignored path (relative, sorted):
    /// a nested repository's `.git`, a `.jj`, `.sl`, a workspace marker or a
    /// Checkpoints store that the walk never listed because it prunes the
    /// ignored directory above it. Measured, never saved, and its history
    /// exists nowhere else unless the owner says so.
    pub protected_in_ignored: Vec<String>,
    /// Entries INSIDE an ignored path, files or directories, whose name is
    /// a private aside name ([`is_aside_name`]), found by the same pass
    /// (relative, sorted). Empty when the pass did not run.
    pub aside_in_ignored: Vec<String>,
    /// The wall clock (ns since the epoch) taken BEFORE the walk made its
    /// first stat. This records when the observations began; it never makes
    /// a stat tuple sufficient proof of a file's content.
    pub started_at_ns: i128,
}

impl Walked {
    /// The entries as classifier input.
    pub fn files(&self) -> Vec<TreeFile> {
        self.entries
            .iter()
            .map(|entry| TreeFile {
                path: entry.path.clone(),
                bytes: match entry.kind {
                    WalkEntryKind::File { size, .. } => size,
                    WalkEntryKind::Link { .. } => 0,
                },
            })
            .collect()
    }
}

/// Walk the tree under `policy` and measure what the walk pruned.
///
/// Typed refusals: the walk's budget refusals (`files/walk-budget-exceeded`),
/// which mean no honest totals exist. Unreadable paths are not refusals; they
/// come back in [`Walked::cannot_tell`].
pub fn observe(
    rooted: &PlatformRootedDir,
    root: &Path,
    policy: &Policy,
) -> Result<Walked, CheckpointError> {
    observe_inner(rooted, Some(root), policy, true)
}

/// Whether [`observe_names`] measures the ignored roots' bytes all the same:
/// Windows and macOS read each entry's size with its name.
pub const NAMES_CARRY_SIZES: bool = cfg!(any(windows, target_os = "macos"));

/// [`observe`], counting the files beneath the ignored roots by name only:
/// their bytes are not measured (zero), which on Linux spares a `stat` of
/// every file in them. Every name is still listed, so what the walk finds
/// beneath them (metadata, aside names, mounts) is the same. Elsewhere it
/// is [`observe`].
pub fn observe_names(
    rooted: &PlatformRootedDir,
    root: &Path,
    policy: &Policy,
) -> Result<Walked, CheckpointError> {
    observe_inner(rooted, Some(root), policy, false)
}

/// [`observe`] without measuring what the walk pruned: the files a save
/// would capture, and what could not be read, which is all a verification
/// needs. Ignored roots are listed with zero counts.
pub fn observe_files(
    rooted: &PlatformRootedDir,
    policy: &Policy,
) -> Result<Walked, CheckpointError> {
    observe_inner(rooted, None, policy, true)
}

fn observe_inner(
    rooted: &PlatformRootedDir,
    measure_under: Option<&Path>,
    policy: &Policy,
    sizes: bool,
) -> Result<Walked, CheckpointError> {
    // macOS measures through its own walk, which reads sizes with names.
    #[cfg(target_os = "macos")]
    let _ = sizes;
    let started_at_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i128);
    #[cfg(target_os = "macos")]
    let mount_observation = measure_under.map(|path| darwin::MountObservation::start(rooted, path));
    let observed = observe_tree(
        rooted,
        &policy.boundary,
        &policy.ignore,
        WalkBudgets::default(),
        ObserveOptions {
            extra_protected_names: &EXTRA_PROTECTED_NAMES,
        },
    )?;
    let Measured {
        roots: ignored_roots,
        mut cannot_tell,
        metadata: protected_in_ignored,
        mounts: mounts_in_ignored,
        aside: aside_in_ignored,
    } = match measure_under {
        #[cfg(target_os = "macos")]
        Some(path) => darwin::measure_ignored(rooted, path, &observed.ignored),
        #[cfg(not(target_os = "macos"))]
        Some(root) => measure_ignored(root, &observed.ignored, sizes),
        None => Measured {
            roots: observed
                .ignored
                .iter()
                .map(|row| IgnoredRoot {
                    path: row.path.clone(),
                    files: 0,
                    bytes: 0,
                })
                .collect(),
            ..Measured::default()
        },
    };
    let mut mounts = observed.walk.mounts;
    mounts.extend(mounts_in_ignored);
    mounts.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a, b));
    mounts.dedup();
    #[cfg(target_os = "macos")]
    match mount_observation {
        Some(Ok(observation)) => observation.check_mounts(&mounts, &mut cannot_tell),
        Some(Err(code)) => cannot_tell.push(CannotTell {
            path: ".".into(),
            code,
        }),
        None => {}
    }
    cannot_tell.extend(observed.unreadable.into_iter().map(|row| CannotTell {
        path: row.path,
        code: row.code,
    }));
    // A fifo, socket or device can be neither read nor rescued: named, not
    // skipped.
    cannot_tell.extend(observed.walk.skipped.into_iter().map(|row| CannotTell {
        path: row.path,
        code: row.kind,
    }));
    Ok(Walked {
        entries: observed.walk.entries,
        ignored_roots,
        protected: observed.protected,
        cannot_tell,
        mounts,
        nested_worktrees: observed.walk.nested_worktrees,
        protected_in_ignored,
        aside_in_ignored,
        started_at_ns,
    })
}

/// What measuring the ignored paths found.
#[derive(Default)]
struct Measured {
    roots: Vec<IgnoredRoot>,
    cannot_tell: Vec<CannotTell>,
    /// Protected metadata beneath an ignored root.
    metadata: Vec<String>,
    /// Mount points beneath an ignored root: another filesystem's data, so
    /// neither counted as this tree's bytes nor read (a network mount here
    /// would turn a status into an hours-long crawl).
    mounts: Vec<String>,
    /// Private aside names beneath an ignored root.
    aside: Vec<String>,
}

/// Version-control directories other than the three the capture boundary
/// protects: finding one under an ignored path means history that exists
/// nowhere else, just as a `.git` does.
const OTHER_VCS_NAMES: [&str; 8] = crate::git::OTHER_VCS_ROOT_NAMES;

/// Names that are version-control or workspace metadata wherever they sit.
/// Compared without regard to ASCII case: on a case-insensitive volume
/// `.GIT` IS `.git`, and flagging a lookalike on a case-sensitive one costs
/// only a refusal that names it.
pub(crate) fn is_metadata_name(name: &str) -> bool {
    checkpoint_format::layout::VCS_METADATA_NAMES
        .iter()
        .chain(OTHER_VCS_NAMES.iter())
        .chain(std::iter::once(&crate::registry::MARKER_FILE))
        .any(|known| known.eq_ignore_ascii_case(name))
}

/// A name the guarded removal or a restore gives an entry it has moved
/// aside (`ckpt-aside-<pid>-<random>.tmp`), or one it could not put back
/// (`ckpt-recovered-...`), or a staging directory a `ws restore` left
/// (`.ckpt-restore-<workspace>-<op>`, H139) or a `ckpt materialize` left
/// (`.ckpt-materialize-<pid>-<random>`, H144) or a `ws new` left
/// (`.ckpt-wsnew-<workspace>-<op>[-git]`, H148). Such an entry holds bytes whose
/// original name is recorded nowhere in this tree, so no rescue may hold them
/// as themselves and no ignore rule may make them disposable (H136).
pub(crate) fn is_aside_name(name: &str) -> bool {
    name.starts_with("ckpt-aside-")
        || name.starts_with("ckpt-recovered-")
        || name.starts_with(crate::restore::STAGING_PREFIX)
        || name.starts_with(checkpoint_reconcile::FRESH_STAGING_PREFIX)
        || name.starts_with(crate::create::STAGING_PREFIX)
        || name.starts_with(crate::recycle::STAGING_PREFIX)
}

#[cfg(test)]
mod aside_name_tests {
    #[test]
    fn staging_left_by_a_restore_or_a_materialize_is_private() {
        for name in [
            "ckpt-aside-1-ab.tmp",
            "ckpt-recovered-x",
            ".ckpt-restore-ws-0001-ab",
            ".ckpt-materialize-1f-0123456789abcdef",
            ".ckpt-wsnew-ws-0123456789abcdef-01234567",
            ".ckpt-wsnew-ws-0123456789abcdef-01234567-git",
        ] {
            assert!(super::is_aside_name(name), "{name}");
        }
        assert!(!super::is_aside_name("ckpt-materialize"));
    }
}

/// Every private aside name in the tree `walked` describes, rooted at
/// `root`, sorted: any component of a listed file or link (a directory
/// with such a name holds them), the ignored roots themselves, and,
/// beneath the ignored roots, what [`Walked::aside_in_ignored`] holds, or
/// when that pass did not run (`observe_files`), a look at every name there
/// now (`look_inside`).
pub(crate) fn aside_names(root: &Path, walked: &Walked, look_inside: bool) -> Vec<String> {
    let mut found: Vec<String> = walked
        .entries
        .iter()
        .map(|e| e.path.as_str())
        .chain(walked.ignored_roots.iter().map(|r| r.path.as_str()))
        .filter(|path| path.split('/').any(is_aside_name))
        .map(str::to_string)
        .collect();
    found.extend(walked.aside_in_ignored.iter().cloned());
    if look_inside {
        let rows: Vec<PrunedRow> = walked
            .ignored_roots
            .iter()
            .map(|r| PrunedRow {
                path: r.path.clone(),
                kind: EntryKind::Unknown,
            })
            .collect();
        found.extend(measure_ignored(root, &rows, false).aside);
    }
    found.sort_by(|a, b| checkpoint_capture::utf16_code_unit_cmp(a, b));
    found.dedup();
    found
}

/// Does a directory listing these entries (name, is a directory) hold
/// history H2 protects by its layout: a bare repository or a Checkpoints
/// store? Metadata NAMES among the entries are [`is_metadata_name`]'s.
pub(crate) fn is_repository_listing(names: &[(String, bool)]) -> bool {
    let entries = || names.iter().map(|(name, is_dir)| (name.as_str(), *is_dir));
    looks_like_store(entries()) || looks_like_bare_repo(entries())
}

/// Does a directory holding these entries look like a BARE git repository
/// (`HEAD` beside `objects/` and `refs/`, no `.git` around it)? Its history
/// is as unique as a working repository's.
pub(crate) fn looks_like_bare_repo<'a>(names: impl Iterator<Item = (&'a str, bool)>) -> bool {
    let (mut head, mut objects, mut refs) = (false, false, false);
    for (name, is_dir) in names {
        match (name, is_dir) {
            ("HEAD", false) => head = true,
            ("objects", true) => objects = true,
            ("refs", true) => refs = true,
            _ => {}
        }
    }
    head && objects && refs
}

/// Does a directory holding exactly these entries look like a Checkpoints
/// store (`store.json` beside `heads/`, `records/` and `objects/`)? A store
/// holds checkpoints that exist nowhere else.
pub(crate) fn looks_like_store<'a>(names: impl Iterator<Item = (&'a str, bool)>) -> bool {
    let (mut config, mut heads, mut records, mut objects) = (false, false, false, false);
    for (name, is_dir) in names {
        match (name, is_dir) {
            ("store.json", false) => config = true,
            ("heads", true) => heads = true,
            ("records", true) => records = true,
            ("objects", true) => objects = true,
            _ => {}
        }
    }
    config && heads && records && objects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_is_recognised_by_its_four_parts_and_nothing_less() {
        let all = [
            ("store.json", false),
            ("heads", true),
            ("records", true),
            ("objects", true),
        ];
        assert!(looks_like_store(all.iter().copied()));
        // Extra entries do not matter; a missing part does.
        assert!(looks_like_store(all.iter().copied().chain([("tmp", true)])));
        for skip in 0..all.len() {
            let partial = all.iter().copied().enumerate().filter(|(i, _)| *i != skip);
            assert!(!looks_like_store(partial.map(|(_, entry)| entry)));
        }
        // A FILE named `heads` is not a directory of heads.
        assert!(!looks_like_store(
            [
                ("store.json", false),
                ("heads", false),
                ("records", true),
                ("objects", true)
            ]
            .into_iter()
        ));
    }

    #[test]
    fn other_vcs_names_and_case_variants_are_metadata_and_a_bare_repo_is_recognised() {
        for name in [
            ".hg",
            ".svn",
            ".bzr",
            ".GIT",
            ".Hg",
            ".Checkpoint-Workspace",
        ] {
            assert!(is_metadata_name(name), "{name}");
        }
        for name in [".github", ".gitmodules", "hg", ".svnignore"] {
            assert!(!is_metadata_name(name), "{name}");
        }
        let bare = [
            ("HEAD", false),
            ("objects", true),
            ("refs", true),
            ("config", false),
        ];
        assert!(looks_like_bare_repo(bare.iter().copied()));
        // HEAD must be a file, objects and refs directories.
        assert!(!looks_like_bare_repo(
            [("HEAD", true), ("objects", true), ("refs", true)].into_iter()
        ));
        assert!(!looks_like_bare_repo(
            [("HEAD", false), ("objects", true)].into_iter()
        ));
    }

    #[test]
    fn metadata_names_are_the_vcs_ones_and_the_workspace_marker() {
        for name in [".git", ".jj", ".sl", ".checkpoint-workspace"] {
            assert!(is_metadata_name(name), "{name}");
        }
        for name in [".gitignore", ".github", "git", ".ckptignore", "jj"] {
            assert!(!is_metadata_name(name), "{name}");
        }
    }
}
