//! Refuse a restore whose outcome would depend on a case rule this engine
//! cannot hold for the whole destination (docs/HAZARDS.md W24, issue #136).
//!
//! Off APFS, a restore folds names only where the WHOLE volume is proven to
//! fold (NTFS, FAT, exFAT, SMB, a case probe that saw it) and compares them
//! exactly where the whole volume is proven exact. Two kinds of destination
//! are neither:
//!
//! - **Per-directory flags** (Linux ext4, f2fs, tmpfs, bcachefs): every
//!   directory carries its own `FS_CASEFOLD_FL` (`chattr +F`), so a `+F`
//!   directory can sit under a case-sensitive root and a `-F` one inside a
//!   `+F` parent. The plan compares names exactly there. Every directory the
//!   plan touches (the scope roots, the parents of every planned write and
//!   delete, which are also the rescue's required paths, and every ancestor
//!   up to the root) must be proven exact. A `+F` directory or one that cannot
//!   be asked refuses, naming that directory.
//! - **Unproven** (an `uncertain` root such as 9p, NFS or virtiofs, or a
//!   `may_fold_case` root such as xfs `ascii-ci` or an overlay whose case
//!   probe had nothing to answer with): the plan compares exactly, which is
//!   right only if two spellings of one name never meet. A planned write or
//!   delete whose path (or an ancestor directory of it) has a variant among
//!   the selected checkpoint paths, the observed destination entries and
//!   specials, the scope roots, the entries of every touched directory as
//!   listed now (empty directories included) or the other planned changes
//!   refuses, naming the directory and both spellings. Variants are judged by
//!   the widest fold any backing filesystem may apply
//!   ([`checkpoint_fs::apfs::widest_case_key`]: full case folding, canonical
//!   decomposition, NTFS's fold, Turkic dotted I). No case rule is probed:
//!   the answer could not be trusted, and a fold too wide only refuses.
//!
//! A plan that changes nothing is never refused: nothing it does depends on
//! a case rule.
//!
//! The check runs twice, both times before consent, rescue or any change:
//! while the plan is made (from its effects and selection, so `--dry-run`
//! and previews refuse too), and inside the executor (from the execute-time
//! announcement: every path it will create, overwrite, relink or delete, and
//! every entry when a pass after an unconfirmed durability barrier rewrites
//! them all), so a library caller and a file edited after planning are
//! covered. Directories are probed live each time, the root included. A
//! directory flipped to `+F` during the run is caught by the live boundary
//! guard ([`crate::LiveTreeAuthority::folds_under`]) and by the delete pass,
//! which re-asks every target's directories before it unlinks.
//!
//! Cost: nothing for a plan that changes nothing, on APFS, on a proven
//! case-insensitive volume, or on a proven exact one without per-directory
//! flags (btrfs, ramfs, a probed xfs). On a per-directory filesystem, one
//! probe (a no-follow walk to the directory, `fstatfs` and
//! `FS_IOC_GETFLAGS`) per distinct existing directory on the paths from the
//! root to each change and scope root, the root included. Directories below
//! one that does not exist are not probed. On an unproven root, one bounded
//! listing per distinct touched directory and one fold per path component.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use checkpoint_format::{error::refusal, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::widest_case_key;
use checkpoint_fs::{DirSemanticsProbe, NameSemantics};

use crate::announce::{Announcement, ManifestEntry};
use crate::manifest::{TreeManifest, TreeObservation};
use crate::plan::Effect;
use crate::LiveTreeAuthority;

/// The refusal code.
pub const CODE: &str = "restore/per-dir-casefold-unsupported";

/// Where proper support is tracked.
pub const TRACKING_ISSUE: &str = "https://github.com/JimmyMederos/checkpoints/issues/136";

/// How the destination root's case rule reaches the rest of the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestinationCaseRule {
    /// One proven rule for the whole volume (APFS through its own policy,
    /// NTFS/FAT/exFAT/SMB, btrfs, ramfs, a probed xfs or zfs): nothing to ask.
    Uniform,
    /// Every directory carries its own casefold flag (ext4, f2fs, tmpfs,
    /// bcachefs).
    PerDirectory,
    /// The root could not prove its rule (`uncertain` or `may_fold_case`).
    Unproven,
}

impl DestinationCaseRule {
    /// The rule for a root with these semantics.
    pub fn of(names: NameSemantics, per_dir_casefold: bool, apfs: bool) -> Self {
        if apfs {
            Self::Uniform
        } else if per_dir_casefold {
            Self::PerDirectory
        } else if names.is_proven_case_insensitive() {
            Self::Uniform
        } else if names.uncertain || names.may_fold_case {
            Self::Unproven
        } else {
            Self::Uniform
        }
    }
}

/// One directory's answer on a per-directory filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirCaseRule {
    /// Its casefold flag is clear: names compare exactly.
    Exact,
    /// Its casefold flag is set.
    Folds,
    /// The flag could not be read (an ioctl error other than "not
    /// supported"): the semantics fold boundaries to be safe, but nothing
    /// says the directory is case-insensitive, so it is refused as
    /// unreadable, not as casefold.
    Unknown,
}

/// [`DirCaseRule`] of a directory's semantics on a per-directory filesystem
/// (whose types never fold without the flag, so a fold that is only
/// `may_fold_case` or `uncertain` means the flag was not read).
pub(crate) fn case_rule_of(sem: NameSemantics) -> DirCaseRule {
    if sem.case_insensitive {
        DirCaseRule::Folds
    } else if sem.folds_boundaries() {
        DirCaseRule::Unknown
    } else {
        DirCaseRule::Exact
    }
}

/// Why a restore was refused (before it is rendered as an error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaseRuleRefusal {
    /// This directory (root-relative, `""` for the root) folds case on its
    /// own.
    FoldingDirectory(String),
    /// This directory could not be asked.
    UnreadableDirectory(String),
    /// On an unproven root, these two spellings of one name meet in `dir`.
    UnprovenVariants { dir: String, spellings: [String; 2] },
}

impl CaseRuleRefusal {
    fn dir(&self) -> &str {
        match self {
            Self::FoldingDirectory(dir) | Self::UnreadableDirectory(dir) => dir,
            Self::UnprovenVariants { dir, .. } => dir,
        }
    }

    /// The refusal, naming the directory under `root`, before anything was
    /// changed.
    pub fn to_error(&self, root: &std::path::Path) -> CheckpointError {
        self.render(root, "Nothing was changed".to_string(), None)
    }

    /// The refusal of a run that already changed the tree (after the rescue
    /// and the recorded intent): `done` says what was changed, and
    /// `resolve_with` how to finish or undo it, as the other refusals made
    /// part way through a restore do.
    pub(crate) fn to_error_part_way(
        &self,
        root: &std::path::Path,
        done: &str,
        resolve_with: &str,
    ) -> CheckpointError {
        self.render(
            root,
            format!("The restore stopped part way: {done}. {resolve_with}"),
            Some(resolve_with),
        )
    }

    fn render(
        &self,
        root: &std::path::Path,
        outcome: String,
        resolve_with: Option<&str>,
    ) -> CheckpointError {
        let dir = self.dir();
        let shown = if dir.is_empty() {
            root.display().to_string()
        } else {
            root.join(dir).display().to_string()
        };
        let hint = match self {
            Self::UnprovenVariants { .. } => {
                "this filesystem's case rule cannot be confirmed: rename one of the two \
                 spellings (in the checkpoint's source or on disk), `take` only the paths you \
                 need, or restore onto a filesystem that is case-sensitive or \
                 case-insensitive throughout"
            }
            _ => {
                "restore into a directory whose case rule is the same as the whole volume's \
                 (for example remove the casefold flag with `chattr -F` on an empty \
                 directory), or onto a filesystem that is case-sensitive or \
                 case-insensitive throughout"
            }
        };
        let (reason, why) = match self {
            Self::FoldingDirectory(_) => (
                "casefold-directory",
                format!(
                    "{shown} is a case-insensitive (casefold, `chattr +F`) directory on a \
                     filesystem where each directory has its own case rule, and this restore \
                     changes paths there"
                ),
            ),
            Self::UnreadableDirectory(_) => (
                "unreadable-directory",
                format!(
                    "{shown} could not be checked for its case rule or listed, and this restore \
                     changes paths there"
                ),
            ),
            Self::UnprovenVariants { spellings, .. } => (
                "case-folding-unproven",
                format!(
                    "this filesystem may treat names that differ only by case or Unicode form \
                     as one name and cannot be asked, and this restore changes {:?} where {:?} \
                     also exists in {shown}",
                    spellings[0], spellings[1]
                ),
            ),
        };
        let mut detail = JsonObject::from([
            ("directory", JsonValue::from(dir)),
            ("reason", JsonValue::from(reason)),
            ("issue", JsonValue::from(TRACKING_ISSUE)),
            ("hint", JsonValue::from(hint)),
        ]);
        if let Some(resolve_with) = resolve_with {
            detail.set("resolve_with", JsonValue::from(resolve_with));
        }
        if let Self::UnprovenVariants { spellings, .. } = self {
            detail.set(
                "paths",
                JsonValue::Array(
                    spellings
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            );
        }
        refusal(
            CODE,
            format!(
                "{why}. Restores that depend on per-directory or unconfirmed case folding are not \
                 supported yet (see {TRACKING_ISSUE}). {outcome}"
            ),
            detail,
        )
    }
}

/// Every directory on the way from the root to each planned change's parent
/// and to each scope root, the root (`""`) included, shallowest first.
pub fn touched_dirs<'a>(
    effect_paths: impl IntoIterator<Item = &'a str>,
    scope_roots: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut dirs: BTreeSet<(usize, String)> = BTreeSet::new();
    dirs.insert((0, String::new()));
    let mut add_with_ancestors = |dir: &str| {
        let dir = dir.trim_matches('/');
        if dir.is_empty() {
            return;
        }
        for (depth, (at, _)) in dir
            .match_indices('/')
            .chain(std::iter::once((dir.len(), "")))
            .enumerate()
        {
            dirs.insert((depth + 1, dir[..at].to_string()));
        }
    };
    for path in effect_paths {
        if let Some((parent, _)) = path.trim_matches('/').rsplit_once('/') {
            add_with_ancestors(parent);
        }
    }
    for root in scope_roots {
        add_with_ancestors(root);
    }
    dirs.into_iter().map(|(_, dir)| dir).collect()
}

/// Check every touched directory on a per-directory filesystem by `probe`,
/// the root (`""`) included, shallowest first. Directories below one that
/// does not exist are skipped (they do not exist either, and are created
/// under the last existing directory's rule). A root that cannot be asked
/// refuses.
pub fn check_per_directory(
    dirs: &[String],
    probe: &mut dyn FnMut(&str) -> DirSemanticsProbe,
) -> Result<(), CaseRuleRefusal> {
    let mut missing: HashSet<&str> = HashSet::new();
    for dir in dirs {
        if !dir.is_empty() {
            let parent = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
            if missing.contains(parent) {
                missing.insert(dir);
                continue;
            }
        }
        match probe(dir) {
            DirSemanticsProbe::Dir(sem) => match case_rule_of(sem) {
                DirCaseRule::Exact => {}
                DirCaseRule::Folds => return Err(CaseRuleRefusal::FoldingDirectory(dir.clone())),
                DirCaseRule::Unknown => {
                    return Err(CaseRuleRefusal::UnreadableDirectory(dir.clone()))
                }
            },
            // Not entered, so nothing beyond it is asked: a change there
            // meets the same boundary and is refused as a mount.
            DirSemanticsProbe::NotDir | DirSemanticsProbe::MountBoundary if !dir.is_empty() => {
                missing.insert(dir);
            }
            DirSemanticsProbe::NotDir
            | DirSemanticsProbe::Unreadable
            | DirSemanticsProbe::MountBoundary => {
                return Err(CaseRuleRefusal::UnreadableDirectory(dir.clone()));
            }
        }
    }
    Ok(())
}

/// On an unproven root: refuse when a planned change's path, or one of its
/// ancestor directories, has a variant under [`widest_case_key`] among the
/// planned changes and `context_paths`. Pure: nothing is probed.
pub fn check_unproven<'a>(
    effect_paths: &[&'a str],
    context_paths: impl IntoIterator<Item = &'a str>,
) -> Result<(), CaseRuleRefusal> {
    // folded prefix -> every exact spelling of it.
    let mut spellings: BTreeMap<String, BTreeSet<&'a str>> = BTreeMap::new();
    for path in effect_paths.iter().copied().chain(context_paths) {
        for (folded, exact) in folded_prefixes(path) {
            spellings.entry(folded).or_default().insert(exact);
        }
    }
    for path in effect_paths {
        for (folded, mine) in folded_prefixes(path) {
            if let Some(other) = spellings
                .get(&folded)
                .and_then(|set| set.iter().find(|spelling| **spelling != mine))
            {
                let dir = mine.rsplit_once('/').map_or("", |(parent, _)| parent);
                return Err(CaseRuleRefusal::UnprovenVariants {
                    dir: dir.to_string(),
                    spellings: [mine.to_string(), other.to_string()],
                });
            }
        }
    }
    Ok(())
}

/// Every component prefix of `path` (`a`, `a/b`, `a/b/c`), keyed component
/// by component with [`widest_case_key`], beside its exact spelling.
fn folded_prefixes(path: &str) -> Vec<(String, &str)> {
    let path = path.trim_matches('/');
    let mut out = Vec::new();
    let mut folded = String::with_capacity(path.len());
    let mut start = 0;
    for end in path
        .match_indices('/')
        .map(|(at, _)| at)
        .chain(std::iter::once(path.len()))
    {
        if !folded.is_empty() {
            folded.push('/');
        }
        folded.push_str(&widest_case_key(&path[start..end]));
        out.push((folded.clone(), &path[..end]));
        start = end + 1;
    }
    out
}

/// The check for one set of changes, decided by the rule. `context_paths`
/// matter on an unproven root only (with `scope_roots`, which are context
/// there too).
pub fn check_case_rule<'a>(
    rule: DestinationCaseRule,
    effect_paths: &[&'a str],
    scope_roots: &[&'a str],
    context_paths: impl IntoIterator<Item = &'a str>,
    probe: &mut dyn FnMut(&str) -> DirSemanticsProbe,
) -> Result<(), CaseRuleRefusal> {
    if effect_paths.is_empty() {
        // Nothing is written, rescued or deleted: no case rule can change
        // the outcome.
        return Ok(());
    }
    match rule {
        DestinationCaseRule::Uniform => Ok(()),
        DestinationCaseRule::PerDirectory => check_per_directory(
            &touched_dirs(effect_paths.iter().copied(), scope_roots.iter().copied()),
            probe,
        ),
        DestinationCaseRule::Unproven => check_unproven(
            effect_paths,
            scope_roots.iter().copied().chain(context_paths),
        ),
    }
}

/// The rule for this authority's destination.
fn rule_for(authority: &LiveTreeAuthority) -> DestinationCaseRule {
    DestinationCaseRule::of(
        authority.name_semantics(),
        authority.supports_per_dir_casefold(),
        authority.apfs_names().is_some(),
    )
}

/// Run the check against the live destination. On an unproven root every
/// touched directory is listed now and its entries join the context, so an
/// empty directory or a special file the observation did not record is a
/// variant too; a directory that cannot be listed refuses.
fn check_live(
    authority: &LiveTreeAuthority,
    effect_paths: &[&str],
    scope_roots: &[&str],
    context: Vec<&str>,
) -> Result<(), CheckpointError> {
    let rule = rule_for(authority);
    if rule == DestinationCaseRule::Uniform || effect_paths.is_empty() {
        return Ok(());
    }
    let refuse = |refused: CaseRuleRefusal| refused.to_error(authority.root_real());
    let mut listed: Vec<String> = Vec::new();
    if rule == DestinationCaseRule::Unproven {
        for dir in touched_dirs(effect_paths.iter().copied(), scope_roots.iter().copied()) {
            let names = list_dir(authority, &dir).map_err(|error| {
                if error.code == "fs/mount-boundary" {
                    // A mount is reported as one, never as a case rule.
                    error
                } else {
                    refuse(CaseRuleRefusal::UnreadableDirectory(dir.clone()))
                }
            })?;
            listed.extend(names.into_iter().map(|name| {
                if dir.is_empty() {
                    name
                } else {
                    format!("{dir}/{name}")
                }
            }));
        }
    }
    check_case_rule(
        rule,
        effect_paths,
        scope_roots,
        context.into_iter().chain(listed.iter().map(String::as_str)),
        &mut |dir| authority.probe_dir(dir),
    )
    .map_err(refuse)
}

/// The names in the directory `dir` now (none when it does not exist or is
/// not a directory).
fn list_dir(authority: &LiveTreeAuthority, dir: &str) -> Result<Vec<String>, CheckpointError> {
    const BUDGET: checkpoint_fs::ByteBudget =
        checkpoint_fs::ByteBudget::custom("dir-entries", 1024 * 1024);
    let rooted = authority.rooted();
    let entries = if dir.is_empty() {
        Some(rooted.walk_list(&rooted.walk_root()?, ".", BUDGET)?)
    } else {
        match rooted.read_dir_bounded(dir, BUDGET) {
            Ok(entries) => entries,
            // Not a directory, or reached through a link (the walk reports a
            // symlink component as a type mismatch too; the restore refuses
            // it on its own): nothing to list here.
            Err(error) if error.code == "fs/type-mismatch" => None,
            Err(error) => return Err(error),
        }
    };
    Ok(entries
        .unwrap_or_default()
        .into_iter()
        .map(|entry| entry.name.to_string_lossy().into_owned())
        .collect())
}

/// Refuse a planned restore onto `authority` whose outcome would depend on
/// per-directory or unconfirmed case folding. `scope_roots` is the selection
/// as spelled on disk and `selection` as spelled in the checkpoint (`None`
/// for the whole root); `source` is the checkpoint and `dest` the
/// observation the plan was made from.
pub fn refuse_unsupported_case_rule(
    authority: &LiveTreeAuthority,
    effects: &[Effect],
    scope_roots: Option<&[String]>,
    selection: Option<&[String]>,
    source: &TreeManifest,
    dest: &TreeObservation,
) -> Result<(), CheckpointError> {
    if rule_for(authority) == DestinationCaseRule::Uniform {
        return Ok(());
    }
    let effect_paths: Vec<&str> = effects.iter().map(Effect::path).collect();
    let roots: Vec<&str> = scope_roots
        .map(|selectors| selectors.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let context: Vec<&str> = source
        .entries()
        .iter()
        .map(|entry| entry.path())
        .filter(|path| {
            selection
                .is_none_or(|selectors| checkpoint_capture::in_selection_for(selectors, path, None))
        })
        .chain(dest.entries.iter().map(|entry| entry.path()))
        .chain(dest.specials.iter().map(|special| special.path.as_str()))
        .collect();
    check_live(authority, &effect_paths, &roots, context)
}

/// The executor's check, from what it is about to do, before consent,
/// rescue or any change: every path the execute-time `announcement`
/// creates, overwrites, relinks, chmods (a byte-identical file whose mode
/// is repaired) or deletes, every directory it empties, every write it
/// could not place (`write_refused`, `blocked_writes`: preflight may clear
/// one whose parent is a file being deleted, and the write pass then makes
/// it), and every writable entry when the pass rewrites them all
/// (`rewrite_files`, after an unconfirmed durability barrier). On an
/// unproven root every writable entry counts, measured or not: a variant
/// there is refused whether or not this run's measurement saw a
/// difference, so a file edited after it cannot slip through. On a
/// per-directory filesystem the write pass also asks each written path's
/// directories live (`write_pass::guard_write`).
pub(crate) fn refuse_for_execution(
    authority: &LiveTreeAuthority,
    entries: &[ManifestEntry],
    delete_paths: &[String],
    announcement: &Announcement,
    rewrite_files: bool,
    skipped_writes: &std::collections::HashSet<&str>,
) -> Result<(), CheckpointError> {
    let rule = rule_for(authority);
    if rule == DestinationCaseRule::Uniform {
        return Ok(());
    }
    let mut changes: Vec<&str> = announcement
        .creates
        .iter()
        .map(String::as_str)
        .chain(announcement.overwrites.iter().map(|row| row.path.as_str()))
        .chain(announcement.relinks.iter().map(String::as_str))
        .chain(announcement.mode_repairs.iter().map(String::as_str))
        .chain(announcement.deletes.iter().map(|row| row.path.as_str()))
        .chain(announcement.emptied_dirs.iter().map(String::as_str))
        .chain(
            announcement
                .write_refused
                .iter()
                .map(|row| row.path.as_str()),
        )
        .chain(
            announcement
                .blocked_writes
                .iter()
                .map(|row| row.path.as_str()),
        )
        .collect();
    if rewrite_files || rule == DestinationCaseRule::Unproven {
        changes.extend(
            entries
                .iter()
                .map(ManifestEntry::path)
                .filter(|path| !skipped_writes.contains(path)),
        );
        changes.extend(delete_paths.iter().map(String::as_str));
    }
    changes.sort_unstable();
    changes.dedup();
    let context: Vec<&str> = entries
        .iter()
        .map(ManifestEntry::path)
        .chain(delete_paths.iter().map(String::as_str))
        .collect();
    check_live(authority, &changes, &[], context)
}

/// The write pass's live check of one path it is about to write, chmod or
/// link, on a per-directory filesystem: every directory from the root to
/// the path's parent, asked through one held-handle walk just before the
/// write. A mount on the way is left to the write's own no-cross-mount walk.
/// Refuses part way (the rescue is kept and the intent recorded).
pub(crate) fn refuse_folding_write_path(
    authority: &LiveTreeAuthority,
    rel: &str,
    resolve_with: &str,
) -> Result<(), CheckpointError> {
    if !authority.supports_per_dir_casefold() {
        return Ok(());
    }
    let refused = match authority.chain_case_rule(rel) {
        crate::ChainCaseRule::Folds(dir) => CaseRuleRefusal::FoldingDirectory(dir),
        crate::ChainCaseRule::Unreadable(dir) => CaseRuleRefusal::UnreadableDirectory(dir),
        crate::ChainCaseRule::Exact | crate::ChainCaseRule::MountBoundary(_) => return Ok(()),
    };
    Err(refused.to_error_part_way(
        authority.root_real(),
        &format!(
            "nothing was written to {rel:?}; files this restore deletes may already be gone and \
             files written before it may already be in place"
        ),
        resolve_with,
    ))
}

/// [`refuse_folding_write_path`] for the held parent directory the write
/// is about to rename into, asked through its handle (`sem`).
pub(crate) fn refuse_folding_held_parent(
    authority: &LiveTreeAuthority,
    sem: NameSemantics,
    rel: &str,
    resolve_with: &str,
) -> Result<(), CheckpointError> {
    let parent = rel
        .trim_matches('/')
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent);
    let refused = match case_rule_of(sem) {
        DirCaseRule::Exact => return Ok(()),
        DirCaseRule::Folds => CaseRuleRefusal::FoldingDirectory(parent.to_string()),
        DirCaseRule::Unknown => CaseRuleRefusal::UnreadableDirectory(parent.to_string()),
    };
    Err(refused.to_error_part_way(
        authority.root_real(),
        &format!(
            "nothing was written to {rel:?}; files this restore deletes may already be gone and \
             files written before it may already be in place"
        ),
        resolve_with,
    ))
}

#[cfg(test)]
#[path = "casefold_guard_tests.rs"]
mod tests;
