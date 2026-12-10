//! The case-rule guard inside the executor (W24, issue #136): the checks
//! [`crate::casefold_guard`] makes while a restore is planned, made again
//! against what the executor is about to do, and made live at each effect.
//! One builder and one check for the whole execution set, one live check for
//! every effect, one error mapping for both.
//!
//! - The execution set ([`refuse_for_execution`]): every path the
//!   execute-time announcement creates, overwrites, relinks, chmods or
//!   deletes, every directory it empties or clears, every write it could not
//!   place, every planned delete (gone ones included: the husk pass still
//!   removes their emptied parents), and every entry when the pass rewrites
//!   them all. Only paths that change count, on every rule: a plan that
//!   changes nothing is never refused. The executor runs it before consent
//!   (the dry run too) and again, measured anew, after the rescue and before
//!   the intent is recorded, so a change made while the rescue ran refuses
//!   with nothing recorded. Each time a superseding run's refusal names the
//!   way out by hand ([`crate::casefold_guard::attach_by_hand`]).
//! - At each effect ([`refuse_live`]): right before a publish, link, chmod,
//!   unlink or directory removal, or before a missing parent is made, the
//!   path is asked again. Per-directory: the chain from the root through
//!   held handles, and for a file the held parent at each staging point.
//!   Unproven: the path is walked from the root through held handles, and
//!   each directory on the way is listed: a component must be the only
//!   spelling of its name there under
//!   [`checkpoint_fs::apfs::widest_case_key`] (the child is opened before
//!   its parent is listed and opened again after, and the two must be one
//!   directory), and a missing component is looked for in the nearest
//!   existing directory, where it is about to be made. A file is walked
//!   before the engine makes its missing parents or stages it, and again
//!   at the last staging point, where its leaf is listed in the very
//!   directory the publish renames into: that walk must reach that
//!   directory at its path, or the publish refuses (`restore/write-failed`),
//!   since the rename goes by the held handle. A refusal there says what was
//!   already changed and how to finish or undo it, by hand too.
//! - Errors ([`crate::casefold_guard::case_refusal_of`]): a directory that
//!   cannot be opened or listed (permissions, a mount, a non-directory on
//!   the way) is not a case rule; an effect that goes by path meets the
//!   same error and reports it under its own code (a publish into a held
//!   parent does not, and refuses instead). A listing past its budget is
//!   refused as too large to check. Only a casefold flag query that failed
//!   is called one.
//!
//! Cost: nothing on APFS or a uniform volume. Elsewhere the execution set is
//! measured once more after the rescue. Per effect, on a per-directory
//! filesystem, one walk of the chain (`fstatfs` and `FS_IOC_GETFLAGS` per
//! level), plus the held parent at each staging point; on an unproven root,
//! one bounded listing of each directory on the path (two opens per level),
//! twice for a file.

use std::collections::HashSet;
use std::path::Path;

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::apfs::widest_case_key;
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::{NameSemantics, PlatformDir};

use crate::announce::{Announcement, ManifestEntry};
use crate::casefold_guard::{
    attach_by_hand, case_refusal_of, case_rule_of, check_live, rule_for, CaseRuleRefusal,
    DestinationCaseRule, DirCaseRule, LIST_BUDGET,
};
use crate::describe::RestoreIntent;
use crate::LiveTreeAuthority;

/// Whether effects on this destination are checked live (any rule but a
/// uniform one).
pub(crate) fn checked_live(authority: &LiveTreeAuthority) -> bool {
    rule_for(authority) != DestinationCaseRule::Uniform
}

/// What this run may already have changed when an effect on `rel` is
/// refused part way; `mode` for a chmod.
pub(crate) fn effect_done(rel: &str, mode: bool) -> String {
    format!(
        "nothing was {} {rel:?}; other paths this run deletes or writes (in parallel, too) may \
         already be deleted or in place",
        if mode { "changed on" } else { "written to" }
    )
}

/// What the executor will change, as measured.
pub(crate) struct PlannedChanges<'a> {
    pub(crate) entries: &'a [ManifestEntry],
    pub(crate) delete_paths: &'a [String],
    pub(crate) announcement: &'a Announcement,
    /// Byte-identical files whose mode the write pass repairs.
    pub(crate) mode_repairs: &'a [String],
    /// Directories a whole-tree `--abort` removes before writing back the
    /// file or link they replaced.
    pub(crate) blocking_dirs: &'a [String],
    /// A pass after an unconfirmed durability barrier rewrites every entry.
    pub(crate) rewrite_files: bool,
    pub(crate) skipped_writes: &'a HashSet<&'a str>,
}

impl<'a> PlannedChanges<'a> {
    /// The plan's entries and deletes, and what the announcement measured.
    pub(crate) fn of(
        plan: &'a crate::execute::RestorePlan,
        announcement: &'a Announcement,
        skipped_writes: &'a HashSet<&'a str>,
    ) -> Self {
        PlannedChanges {
            entries: &plan.entries,
            delete_paths: &plan.delete_paths,
            announcement,
            mode_repairs: &[],
            blocking_dirs: &[],
            rewrite_files: false,
            skipped_writes,
        }
    }

    /// The mode repairs, an abort's blocking directories, and whether every
    /// entry is rewritten.
    pub(crate) fn with(
        self,
        mode_repairs: &'a [String],
        blocking_dirs: &'a [String],
        rewrite_files: bool,
    ) -> Self {
        PlannedChanges {
            mode_repairs,
            blocking_dirs,
            rewrite_files,
            ..self
        }
    }

    /// Every path the executor changes (see the module docs), sorted.
    fn changes(&self) -> Vec<&'a str> {
        let announcement = self.announcement;
        let mut changes: Vec<&str> = announcement
            .creates
            .iter()
            .map(String::as_str)
            .chain(announcement.overwrites.iter().map(|row| row.path.as_str()))
            .chain(announcement.relinks.iter().map(String::as_str))
            .chain(self.mode_repairs.iter().map(String::as_str))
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
            .chain(self.blocking_dirs.iter().map(String::as_str))
            // Planned deletes, gone ones included: their emptied parents are
            // removed by the husk pass whatever this run measured.
            .chain(self.delete_paths.iter().map(String::as_str))
            .collect();
        if self.rewrite_files {
            changes.extend(
                self.entries
                    .iter()
                    .map(ManifestEntry::path)
                    .filter(|path| !self.skipped_writes.contains(path)),
            );
        }
        changes.sort_unstable();
        changes.dedup();
        changes
    }
}

/// THE execution-set check (see the module docs), before consent and again
/// after the rescue. `by_hand` is the way out of the interrupted restore
/// this run supersedes, if any: its `--continue` and `--abort` are refused
/// here too.
pub(crate) fn refuse_for_execution(
    authority: &LiveTreeAuthority,
    planned: &PlannedChanges<'_>,
    by_hand: Option<&str>,
) -> Result<(), CheckpointError> {
    if !checked_live(authority) {
        return Ok(());
    }
    let context: Vec<&str> = planned
        .entries
        .iter()
        .map(ManifestEntry::path)
        .chain(planned.delete_paths.iter().map(String::as_str))
        .collect();
    check_live(authority, &planned.changes(), &[], context)
        .map_err(|error| attach_by_hand(error, by_hand))
}

/// Where a live question about a path is asked (see [`refuse_live`]).
pub(crate) enum LivePoint<'a> {
    /// Right before an effect that reaches the path by name: an unlink, a
    /// directory removal, a chmod, a link, or a missing parent made for a
    /// write.
    Path,
    /// A file publish, before the engine makes any missing directory or
    /// staging file: asked as for [`LivePoint::Path`], and asked again at
    /// the last staging point, where the directory the publish renames into
    /// is held.
    BeforeStaging,
    /// The file is staged in `parent`, the directory the publish renames
    /// into; `last` right before that rename.
    Staged { parent: &'a PlatformDir, last: bool },
}

/// What a live refusal can say about the run it stops.
pub(crate) struct LiveSite<'a> {
    pub(crate) authority: &'a LiveTreeAuthority,
    pub(crate) resolve_with: &'a str,
    /// The run's intent and control directory, for the way out by hand.
    pub(crate) recover: Option<(&'a RestoreIntent, &'a Path)>,
}

/// THE live check, right before an effect on `rel` (see the module docs).
/// `done` says what this run already changed.
pub(crate) fn refuse_live(
    site: &LiveSite<'_>,
    rel: &str,
    point: LivePoint<'_>,
    done: &dyn Fn() -> String,
) -> Result<(), CheckpointError> {
    let authority = site.authority;
    let refused = match (rule_for(authority), point) {
        (DestinationCaseRule::Uniform, _) => None,
        (DestinationCaseRule::PerDirectory, LivePoint::Path | LivePoint::BeforeStaging) => {
            match authority.chain_case_rule(rel) {
                crate::ChainCaseRule::Folds(dir) => Some(CaseRuleRefusal::FoldingDirectory(dir)),
                crate::ChainCaseRule::Unknown(dir) => {
                    Some(CaseRuleRefusal::UnreadableDirectory(dir))
                }
                crate::ChainCaseRule::Exact | crate::ChainCaseRule::Blocked(_) => None,
            }
        }
        (DestinationCaseRule::PerDirectory, LivePoint::Staged { parent, .. }) => {
            held_parent_rule(parent.name_semantics(), parent_of(rel))
        }
        (DestinationCaseRule::Unproven, LivePoint::Path | LivePoint::BeforeStaging) => {
            unproven_chain(authority, rel, None)?
        }
        (DestinationCaseRule::Unproven, LivePoint::Staged { parent, last: true }) => {
            // The engine made the file's missing parents and staged it
            // since the check before staging: say so if it stops here.
            return match unproven_chain(authority, rel, Some(parent))? {
                None => Ok(()),
                Some(refused) => Err(part_way(site, refused, &|| {
                    format!(
                        "{}; the staged copy is removed, and a parent directory made for it \
                         just before, if any, is left in place",
                        done()
                    )
                })),
            };
        }
        (DestinationCaseRule::Unproven, LivePoint::Staged { last: false, .. }) => None,
    };
    match refused {
        None => Ok(()),
        Some(refused) => Err(part_way(site, refused, done)),
    }
}

/// A held parent's own answer on a per-directory filesystem.
fn held_parent_rule(sem: NameSemantics, parent: &str) -> Option<CaseRuleRefusal> {
    match case_rule_of(sem) {
        DirCaseRule::Exact => None,
        DirCaseRule::Folds => Some(CaseRuleRefusal::FoldingDirectory(parent.to_string())),
        DirCaseRule::Unknown => Some(CaseRuleRefusal::UnreadableDirectory(parent.to_string())),
    }
}

fn part_way(
    site: &LiveSite<'_>,
    refused: CaseRuleRefusal,
    done: &dyn Fn() -> String,
) -> CheckpointError {
    let by_hand = site
        .recover
        .map(|(intent, control)| crate::describe::release_record_by_hand(intent, control));
    refused.to_error_part_way(
        site.authority.root_real(),
        &done(),
        site.resolve_with,
        by_hand.as_deref(),
    )
}

fn parent_of(rel: &str) -> &str {
    rel.trim_matches('/')
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// On an unproven root: walk `rel` from the root through held handles (see
/// the module docs). Without `held_parent` (an effect that goes by path), a
/// directory that cannot be opened or listed is left to the effect, which
/// meets the same error. With it (a staged file about to be renamed into
/// that held directory, which no walk will look at again), the walk must
/// reach it and list it: anything less refuses (`restore/write-failed`),
/// since the rename would land wherever that directory now is.
fn unproven_chain(
    authority: &LiveTreeAuthority,
    rel: &str,
    held_parent: Option<&PlatformDir>,
) -> Result<Option<CaseRuleRefusal>, CheckpointError> {
    let rooted = authority.rooted();
    let rel = rel.trim_matches('/');
    let components: Vec<&str> = rel.split('/').collect();
    // The walk stopped short of the leaf: the effect's own error, or for a
    // held parent a refusal.
    let short = |why: String| match held_parent {
        None => Ok(None),
        Some(_) => Err(staged_parent_refusal(
            rel,
            parent_of(rel),
            "staged-parent-unconfirmed",
            &format!("it could not be reached again by its path ({why})"),
        )),
    };
    let mut dir = match rooted.walk_root() {
        Ok(dir) => dir,
        Err(error) => return short(error.to_string()),
    };
    let mut at = String::new();
    for (index, name) in components.iter().copied().enumerate() {
        let last = index + 1 == components.len();
        let path = join(&at, name);
        let listed: &PlatformDir = match held_parent {
            Some(held) if last => {
                if !same_dir(held, &dir) {
                    return Err(staged_parent_refusal(
                        rel,
                        &at,
                        "staged-parent-moved",
                        "it was moved or replaced while the file was written",
                    ));
                }
                held
            }
            _ => &dir,
        };
        // The child first, then its parent's listing: a listing that still
        // holds this exact spelling, and no other, names the directory just
        // opened (checked again by identity below).
        let opened = if last {
            None
        } else {
            match rooted.walk_open_dir(&dir, name, &path) {
                Ok(child) => child,
                // Not a directory, a mount, permissions: the effect's own.
                Err(error) => return short(error.to_string()),
            }
        };
        let names = match rooted.walk_list(listed, &at, LIST_BUDGET) {
            Ok(names) => names,
            Err(error) => match case_refusal_of(&error, &at) {
                Some(refused) => return Ok(Some(refused)),
                None => return short(error.to_string()),
            },
        };
        let key = widest_case_key(name);
        let mut exact = false;
        for entry in names {
            let other = entry.name.to_string_lossy();
            if other == name {
                exact = true;
            } else if widest_case_key(&other) == key {
                return Ok(Some(CaseRuleRefusal::UnprovenVariants {
                    dir: at.clone(),
                    spellings: [path, join(&at, &other)],
                }));
            }
        }
        if last {
            return Ok(None);
        }
        // Missing: made under `dir`, where no other spelling is (a held
        // parent below it cannot be there).
        let Some(child) = opened else {
            return short(format!("{path:?} is not there"));
        };
        let again = rooted.walk_open_dir(&dir, name, &path).ok().flatten();
        if !exact || !again.is_some_and(|again| same_dir(&again, &child)) {
            // The name the walk opened changed while it was listed.
            return Ok(Some(CaseRuleRefusal::UnprovenVariants {
                dir: at.clone(),
                spellings: [
                    path.clone(),
                    format!("{path} (renamed while it was checked)"),
                ],
            }));
        }
        dir = child;
        at = path;
    }
    Ok(None)
}

fn same_dir(a: &PlatformDir, b: &PlatformDir) -> bool {
    matches!((a.identity(), b.identity()), (Ok(a), Ok(b)) if a == b)
}

/// The held parent a file was staged in is not confirmed to be the
/// directory at its path any more (`reason`: `staged-parent-moved` or
/// `staged-parent-unconfirmed`): the publish would land somewhere else.
/// The write pass passes it through as its own refusal.
pub(crate) fn staged_parent_refusal(
    rel: &str,
    parent: &str,
    reason: &str,
    why: &str,
) -> CheckpointError {
    checkpoint_format::error::refusal(
        "restore/write-failed",
        format!(
            "refusing to write {rel:?}: the directory {parent:?} it was staged in is not \
             confirmed to be at that path any more: {why}; nothing was written to {rel:?} (the \
             staged copy is removed)"
        ),
        JsonObject::from([
            ("path", JsonValue::from(rel)),
            ("directory", JsonValue::from(parent)),
            ("reason", JsonValue::from(reason)),
        ]),
    )
}

/// Whether `error` is a refusal [`staged_parent_refusal`] made.
pub(crate) fn is_staged_parent_refusal(error: &CheckpointError) -> bool {
    error.code == "restore/write-failed"
        && error
            .detail
            .get("reason")
            .and_then(JsonValue::as_str)
            .is_some_and(|reason| reason.starts_with("staged-parent-"))
}

#[cfg(all(test, unix))]
#[path = "casefold_exec_tests.rs"]
mod tests;
