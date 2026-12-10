//! The case-rule guard inside the executor (W24, issue #136): the checks
//! [`crate::casefold_guard`] makes while a restore is planned, made again
//! against what the executor is about to do, and made live at each effect.
//!
//! - Before consent, rescue or any change ([`refuse_for_execution`]): every
//!   path the execute-time announcement creates, overwrites, relinks, chmods
//!   or deletes, every directory it empties or clears, every write it could
//!   not place, every planned delete (gone ones included: the husk pass
//!   still removes their emptied parents), and every entry when the pass
//!   rewrites them all. Only paths that change count, on every rule: a plan
//!   that changes nothing is never refused.
//! - After the rescue, before the intent is recorded
//!   ([`refuse_changed_since_measurement`]), on a per-directory filesystem:
//!   files in a directory that folds now are measured again, so one edited
//!   or removed since the first measurement refuses while nothing is
//!   recorded (instead of part way, with an intent `--continue` and
//!   `--abort` would meet the same refusal on).
//! - At each effect ([`refuse_live_effect`]): right before a publish, link,
//!   chmod, unlink or directory removal, the path's directories are asked
//!   again (per-directory: the chain through held handles; unproven: the
//!   parent is listed for another spelling under
//!   [`checkpoint_fs::apfs::widest_case_key`]). A refusal there says what
//!   was already changed and how to finish or undo it, by hand too.
//!
//! Cost: nothing on APFS or a uniform volume. On a per-directory filesystem
//! the after-rescue step probes each distinct directory of the plan's
//! entries once (no file is read unless its directory folds), and each
//! effect walks its chain once (`fstatfs` and `FS_IOC_GETFLAGS` per level).
//! On an unproven root each effect lists its parent once.

use std::collections::HashSet;
use std::path::Path;

use checkpoint_format::CheckpointError;
use checkpoint_fs::apfs::widest_case_key;
use checkpoint_fs::{DirSemanticsProbe, NameSemantics};

use crate::announce::{Announcement, ManifestEntry};
use crate::casefold_guard::{
    case_rule_of, check_live, list_dir, rule_for, touched_dirs, CaseRuleRefusal,
    DestinationCaseRule, DirCaseRule,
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

/// What the executor will change, measured before consent.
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
}

/// The executor's check before consent, rescue or any change (see the
/// module docs). `by_hand` is the way out of the interrupted restore this
/// run supersedes, if any: its `--continue` and `--abort` are refused here
/// too.
pub(crate) fn refuse_for_execution(
    authority: &LiveTreeAuthority,
    planned: &PlannedChanges<'_>,
    by_hand: Option<&str>,
) -> Result<(), CheckpointError> {
    if rule_for(authority) == DestinationCaseRule::Uniform {
        return Ok(());
    }
    let announcement = planned.announcement;
    let mut changes: Vec<&str> = announcement
        .creates
        .iter()
        .map(String::as_str)
        .chain(announcement.overwrites.iter().map(|row| row.path.as_str()))
        .chain(announcement.relinks.iter().map(String::as_str))
        .chain(planned.mode_repairs.iter().map(String::as_str))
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
        .chain(planned.blocking_dirs.iter().map(String::as_str))
        // Planned deletes, gone ones included: their emptied parents are
        // removed by the husk pass whatever this run measured.
        .chain(planned.delete_paths.iter().map(String::as_str))
        .collect();
    if planned.rewrite_files {
        changes.extend(
            planned
                .entries
                .iter()
                .map(ManifestEntry::path)
                .filter(|path| !planned.skipped_writes.contains(path)),
        );
    }
    changes.sort_unstable();
    changes.dedup();
    let context: Vec<&str> = planned
        .entries
        .iter()
        .map(ManifestEntry::path)
        .chain(planned.delete_paths.iter().map(String::as_str))
        .collect();
    check_live(authority, &changes, &[], context).map_err(|mut error| {
        if let Some(by_hand) = by_hand {
            error.message = format!(
                "{}. The interrupted restore's `--continue` and `--abort` are refused for the \
                 same reason; {}",
                error.message.trim_end_matches('.'),
                by_hand.trim_end_matches('.')
            );
            error
                .detail
                .set("recover", checkpoint_format::JsonValue::from(by_hand));
        }
        error
    })
}

/// After the rescue, before the intent is recorded, on a per-directory
/// filesystem: measure again every file the plan writes in a directory that
/// folds (or whose flag cannot be read) now. The check before consent proved
/// no change lands there; a file edited, removed or chmodded since would be
/// written part way through the run instead, so it refuses here, with the
/// tree unchanged (the rescue just taken stays as a spare head).
pub(crate) fn refuse_changed_since_measurement(
    authority: &LiveTreeAuthority,
    plan: &crate::execute::RestorePlan,
    skipped_writes: &HashSet<&str>,
) -> Result<(), CheckpointError> {
    if rule_for(authority) != DestinationCaseRule::PerDirectory {
        return Ok(());
    }
    let writable: Vec<&ManifestEntry> = plan
        .entries
        .iter()
        .filter(|entry| !skipped_writes.contains(entry.path()))
        .collect();
    let folding = folding_dirs(
        authority,
        &touched_dirs(writable.iter().map(|entry| entry.path()), []),
    );
    if folding.is_empty() {
        return Ok(());
    }
    let under_folding = |path: &str| {
        let mut parent = path;
        while let Some((dir, _)) = parent.rsplit_once('/') {
            if folding.contains(dir) {
                return true;
            }
            parent = dir;
        }
        folding.contains("")
    };
    let subset: Vec<ManifestEntry> = writable
        .into_iter()
        .filter(|entry| under_folding(entry.path()))
        .cloned()
        .collect();
    if subset.is_empty() {
        return Ok(());
    }
    let (now, mode_repairs) = crate::describe::describe_write_set_measured(
        authority,
        &subset,
        plan.store_root_real.as_deref(),
        &plan.floor_paths,
        &plan.protected_by_boundary,
        &plan.inert_by_boundary,
    )
    .map_err(|e| checkpoint_fs::error::io(e, "measure", "restore targets"))?;
    let changed = now
        .creates
        .iter()
        .chain(now.overwrites.iter().map(|row| &row.path))
        .chain(now.relinks.iter())
        .chain(now.write_refused.iter().map(|row| &row.path))
        .chain(now.blocked_writes.iter().map(|row| &row.path))
        .chain(mode_repairs.iter())
        .next();
    match changed {
        None => Ok(()),
        Some(path) => {
            let mut dir = path.as_str();
            let folded = loop {
                match dir.rsplit_once('/') {
                    Some((parent, _)) if folding.contains(parent) => break parent.to_string(),
                    Some((parent, _)) => dir = parent,
                    None => break String::new(),
                }
            };
            Err(CaseRuleRefusal::FoldingDirectory(folded).to_error(authority.root_real()))
        }
    }
}

/// The touched directories that fold (or whose flag cannot be read) now,
/// shallowest first; below one of them nothing more is asked.
fn folding_dirs(authority: &LiveTreeAuthority, dirs: &[String]) -> HashSet<String> {
    let mut folding: HashSet<String> = HashSet::new();
    let mut skip: HashSet<String> = HashSet::new();
    for dir in dirs {
        let parent = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        if !dir.is_empty() && (skip.contains(parent) || folding.contains(parent)) {
            skip.insert(dir.clone());
            continue;
        }
        match authority.probe_dir(dir) {
            DirSemanticsProbe::Dir(sem) => {
                if case_rule_of(sem) != DirCaseRule::Exact {
                    folding.insert(dir.clone());
                }
            }
            _ if dir.is_empty() => {
                folding.insert(String::new());
            }
            _ => {
                skip.insert(dir.clone());
            }
        }
    }
    folding
}

/// The live check right before an effect on `rel` (a publish, link, chmod,
/// unlink or directory removal): the per-directory chain through held
/// handles, or on an unproven root a listing of the parent for another
/// spelling of the name. `done` says what this run already changed;
/// `recover` is the run's intent and control directory, for the way out by
/// hand.
pub(crate) fn refuse_live_effect(
    authority: &LiveTreeAuthority,
    rel: &str,
    done: &dyn Fn() -> String,
    resolve_with: &str,
    recover: Option<(&RestoreIntent, &Path)>,
) -> Result<(), CheckpointError> {
    let refused = match rule_for(authority) {
        DestinationCaseRule::Uniform => return Ok(()),
        DestinationCaseRule::PerDirectory => match authority.chain_case_rule(rel) {
            crate::ChainCaseRule::Folds(dir) => CaseRuleRefusal::FoldingDirectory(dir),
            crate::ChainCaseRule::Unknown(dir) => CaseRuleRefusal::UnreadableDirectory(dir),
            crate::ChainCaseRule::Exact | crate::ChainCaseRule::Blocked(_) => return Ok(()),
        },
        DestinationCaseRule::Unproven => match variant_beside(authority, rel)? {
            None => return Ok(()),
            Some(refused) => refused,
        },
    };
    Err(part_way(authority, refused, done, resolve_with, recover))
}

/// [`refuse_live_effect`] for a file about to be renamed into the held
/// parent directory whose semantics are `sem` (asked through its handle).
pub(crate) fn refuse_live_held_parent(
    authority: &LiveTreeAuthority,
    sem: NameSemantics,
    rel: &str,
    done: &dyn Fn() -> String,
    resolve_with: &str,
    recover: Option<(&RestoreIntent, &Path)>,
) -> Result<(), CheckpointError> {
    if rule_for(authority) != DestinationCaseRule::PerDirectory {
        return refuse_live_effect(authority, rel, done, resolve_with, recover);
    }
    let parent = parent_of(rel);
    let refused = match case_rule_of(sem) {
        DirCaseRule::Exact => return Ok(()),
        DirCaseRule::Folds => CaseRuleRefusal::FoldingDirectory(parent.to_string()),
        DirCaseRule::Unknown => CaseRuleRefusal::UnreadableDirectory(parent.to_string()),
    };
    Err(part_way(authority, refused, done, resolve_with, recover))
}

fn part_way(
    authority: &LiveTreeAuthority,
    refused: CaseRuleRefusal,
    done: &dyn Fn() -> String,
    resolve_with: &str,
    recover: Option<(&RestoreIntent, &Path)>,
) -> CheckpointError {
    let by_hand =
        recover.map(|(intent, control)| crate::describe::release_record_by_hand(intent, control));
    refused.to_error_part_way(
        authority.root_real(),
        &done(),
        resolve_with,
        by_hand.as_deref(),
    )
}

fn parent_of(rel: &str) -> &str {
    rel.trim_matches('/')
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent)
}

/// On an unproven root: another entry beside `rel` in its parent, now, that
/// any folding filesystem may take for the same name. A parent that cannot
/// be listed refuses with its own error (permissions, a mount, a budget).
fn variant_beside(
    authority: &LiveTreeAuthority,
    rel: &str,
) -> Result<Option<CaseRuleRefusal>, CheckpointError> {
    let rel = rel.trim_matches('/');
    let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let key = widest_case_key(name);
    let other = list_dir(authority, parent)?
        .into_iter()
        .find(|other| other != name && widest_case_key(other) == key);
    Ok(other.map(|other| CaseRuleRefusal::UnprovenVariants {
        dir: parent.to_string(),
        spellings: [
            rel.to_string(),
            if parent.is_empty() {
                other
            } else {
                format!("{parent}/{other}")
            },
        ],
    }))
}

#[cfg(all(test, unix))]
#[path = "casefold_exec_tests.rs"]
mod tests;
