//! Phases 2 and 3 — the RESCUE and the DURABLE INTENT. Nothing below this
//! line may run before the rescue exists, and the intent is written BEFORE
//! anything is unlinked.

use std::collections::HashSet;

use checkpoint_format::{CheckpointError, JsonObject};
use checkpoint_fs::EntryKind;

use super::admission::{VerifiedFresh, WitnessedRescue};
use super::{now_iso, refuse, RestoreContext, Site};
use crate::announce::{Announcement, ManifestEntry};
use crate::describe::{Lineage, RescueNote, RestoreIntent, RestorePhase};
use crate::restore_names::NameResolver;
use crate::RescueSink;

/// Phase 2 — RESCUE FIRST. Nothing below this line may run before it. Every
/// run takes its own: a run that carried an earlier process's rescue could
/// not say what is in it, and deleted files edited since with nothing
/// holding them (docs/HAZARDS.md H133).
pub(crate) fn phase_rescue<S: RescueSink>(
    site: &Site<'_>,
    announcement: &Announcement,
    names: &mut NameResolver<'_>,
    rescue: Option<&S>,
) -> Result<WitnessedRescue, CheckpointError> {
    // Preflight already refused a rescue-less destructive run; restated
    // for the type system (never unreachable! in a safety path).
    let Some(rescue) = rescue else {
        return Err(refuse(
            "restore/no-rescue",
            "a destructive restore requires a rescue sink; the pre-restore tree is captured before anything is unlinked and that is not optional",
            JsonObject::new(),
        ));
    };
    // Check the path before capture. The walk itself uses the held root.
    site.authority.revalidate_binding().map_err(|e| {
        refuse(
            "restore/root-identity-changed",
            e.to_string(),
            JsonObject::new(),
        )
    })?;
    checkpoint_format::seam::pause_point("restore:root-checked-before-rescue");
    names.clear();
    let case_insensitive_non_apfs = site.apfs.is_none() && site.authority.proven_case_insensitive();
    let bindings = if site.apfs.is_none() {
        non_apfs_required_rescue_paths(names, &site.plan.entries, site.skipped_writes)?
    } else {
        Vec::new()
    };
    let coverage_paths = if site.apfs.is_none() {
        non_apfs_coverage_paths(site, announcement, names)?
    } else {
        Vec::new()
    };
    let mut extra_required_paths: Vec<_> = bindings
        .iter()
        .map(|(_, on_disk)| on_disk.clone())
        .collect();
    extra_required_paths.sort_unstable();
    extra_required_paths.dedup();
    // Whatever is replaced or removed has to be in the rescue, also when an
    // ignore rule names it; so has a file whose mode alone changes.
    let required: Vec<&str> = match site.apfs {
        Some(bindings) => bindings.required_rescue_paths(),
        None => extra_required_paths
            .iter()
            .chain(&coverage_paths)
            .chain(announcement.mode_changes.iter().map(|row| &row.path))
            .map(String::as_str)
            .collect(),
    };
    let r = rescue.capture_from_authority(site.authority, &required)?;
    let (rescue_ref, rescue_head, rescue_id) = (r.ref_, r.head, r.id);
    if rescue_ref.is_empty() {
        return Err(refuse(
            "restore/rescue-failed",
            "the rescue capture produced no reference; refusing to delete anything without one",
            JsonObject::new(),
        ));
    }
    // A directory that held nothing has nothing a restore could lose, and
    // every path in it is "created after the rescue".
    let digests = match r.digests {
        Some(digests) => digests.with_case_folding(case_insensitive_non_apfs),
        None if rescue_ref == crate::NOTHING_TO_RESCUE => {
            crate::RescueDigests::empty().with_case_folding(case_insensitive_non_apfs)
        }
        // The sink took a copy but cannot say what is in it. The restore
        // would have to delete and replace on trust: it does not start.
        None => {
            return Err(refuse(
                "restore/rescue-unverifiable",
                format!(
                    "the rescue ({rescue_ref}) cannot say what it holds, so the restore cannot check that \
                     a file is in it before deleting or replacing the file. Nothing was changed"
                ),
                JsonObject::new(),
            ));
        }
    };
    let digests = digests.with_resolved_names(bindings.clone());
    Ok(WitnessedRescue {
        ref_: rescue_ref,
        head: rescue_head,
        id: rescue_id,
        digests,
        extra_required_paths,
        rescue_bindings: bindings,
        coverage_paths,
    })
}

/// Off APFS, ask again after the rescue and before the intent which on-disk
/// entries the writes meet: one that appeared in the rescue window is in no
/// rescue, and the write pass would meet it only after the deletes.
pub(crate) fn recheck_non_apfs_rescue_bindings(
    site: &Site<'_>,
    witnessed: &WitnessedRescue,
    names: &mut NameResolver<'_>,
) -> Result<(), CheckpointError> {
    let reprobed = non_apfs_required_rescue_paths(names, &site.plan.entries, site.skipped_writes)?;
    if reprobed != witnessed.rescue_bindings {
        return Err(refuse(
            "restore/changed-after-rescue",
            "the on-disk entries restore targets meet changed during the rescue. Nothing was changed",
            JsonObject::new(),
        ));
    }
    Ok(())
}

/// Pre-existing files and symlinks off APFS that this restore will delete or
/// replace. Collected before capture so pre-intent coverage refuses before any
/// mutation, while late arrivals after capture stay for the last-look check.
fn non_apfs_coverage_paths(
    site: &Site<'_>,
    announcement: &Announcement,
    names: &mut NameResolver<'_>,
) -> Result<Vec<String>, CheckpointError> {
    let mut raw: Vec<&str> = announcement
        .deletes
        .iter()
        .map(|row| row.path.as_str())
        .chain(announcement.overwrites.iter().map(|row| row.path.as_str()))
        .chain(announcement.relinks.iter().map(String::as_str))
        .collect();
    if site.rewrite_files {
        raw.extend(
            site.plan
                .entries
                .iter()
                .map(ManifestEntry::path)
                .filter(|path| !site.skipped_writes.contains(path)),
        );
    }
    raw.sort_unstable();
    raw.dedup();
    let mut paths = Vec::new();
    for rel in raw {
        let resolved = names.resolve(rel)?;
        let exists = match resolved.kind {
            Some(kind) => matches!(kind, EntryKind::File | EntryKind::Symlink),
            None => match site.rooted.metadata(&resolved.path) {
                Ok(Some(meta)) => matches!(meta.kind, EntryKind::File | EntryKind::Symlink),
                Ok(None) => false,
                Err(error) if error.code == "fs/type-mismatch" => false,
                Err(error) => return Err(error),
            },
        };
        if exists {
            paths.push(resolved.path);
        }
    }
    paths.sort_unstable();
    paths.dedup();
    Ok(paths)
}

/// Verify every pre-existing delete/overwrite target was captured by the rescue
/// BEFORE `restore-intent.json` is written or any tree entry is touched.
pub(crate) fn verify_pre_intent_coverage(
    site: &Site<'_>,
    witnessed: &WitnessedRescue,
    supersede: Option<&RestoreIntent>,
) -> Result<(), CheckpointError> {
    let prior = supersede.map(|p| (p, site.control_dir));
    let ci = site.authority.proven_case_insensitive();
    let apfs = site.authority.apfs_names();
    let exact_paths: Vec<&str> = match site.apfs {
        Some(bindings) => bindings.required_rescue_paths(),
        None => witnessed
            .extra_required_paths
            .iter()
            .map(String::as_str)
            .collect(),
    };
    for path in exact_paths {
        if witnessed.digests.get_exact(path).is_none() {
            return Err(super::rescue_check::pre_intent_missing(
                &witnessed.digests,
                path,
                ci,
                apfs,
                prior,
            ));
        }
    }
    if site.apfs.is_none() {
        for path in &witnessed.coverage_paths {
            if witnessed.digests.get(path).is_none() {
                return Err(super::rescue_check::pre_intent_missing(
                    &witnessed.digests,
                    path,
                    ci,
                    apfs,
                    prior,
                ));
            }
        }
    }
    Ok(())
}

/// Rescue every existing writable leaf reached through a folding directory,
/// including a leaf behind an ignore rule. Use the witnessed spelling for
/// capture and for digest lookup, even if the root itself is case-sensitive.
fn non_apfs_required_rescue_paths(
    names: &mut NameResolver<'_>,
    entries: &[ManifestEntry],
    skipped_writes: &HashSet<&str>,
) -> Result<Vec<(String, String)>, CheckpointError> {
    let mut paths = Vec::new();
    for entry in entries {
        let rel = entry.path();
        if skipped_writes.contains(rel) {
            continue;
        }
        let existing = names.resolve(rel)?;
        if existing.folded && matches!(existing.kind, Some(EntryKind::File | EntryKind::Symlink)) {
            paths.push((rel.to_string(), existing.path));
        }
    }
    Ok(paths)
}

/// Phase 3 — durable evidence, minted bound to this run's own confirmation
/// receipt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn mint_intent(
    verified: &VerifiedFresh<'_>,
    authority: &crate::LiveTreeAuthority,
    plan: &super::RestorePlan,
    apfs: Option<&super::apfs::Bindings>,
    names: &mut NameResolver<'_>,
    rescue: &RescueNote,
    announcement: &Announcement,
    assessment: &crate::announce::Assessment,
    ctx: &RestoreContext,
) -> Result<RestoreIntent, CheckpointError> {
    let root_id = authority.identity_summary();
    let token = verified.token;
    // A first run records its target and rescue; a superseding run keeps the
    // original target and rescue while appending the new rescue to `later_rescues`.
    let (rescue_ref, rescue_head, lineage) = match &ctx.supersede {
        Some(prior) => {
            let Some(mut lineage) = prior.lineage.clone() else {
                return Err(refuse(
                    "restore/no-lineage",
                    "the interrupted record does not say what the restore was for, so it cannot be superseded",
                    JsonObject::new(),
                ));
            };
            lineage.attempt += 1;
            lineage.current_ignore = plan.current_ignore.patterns.clone();
            lineage.resolved_planned_paths = true;
            if rescue.rescue_ref != crate::NOTHING_TO_RESCUE {
                lineage.later_rescues.push(rescue.clone());
            }
            (
                prior.rescue_ref.clone(),
                prior.rescue_head.clone(),
                Some(lineage),
            )
        }
        None => (
            rescue.rescue_ref.clone(),
            rescue.rescue_head.clone(),
            ctx.target.clone().map(|target| Lineage {
                target,
                rescue_id: rescue.rescue_id.clone(),
                later_rescues: Vec::new(),
                attempt: 1,
                durability_unconfirmed: false,
                durability_dirs: None,
                resolved_planned_paths: true,
                current_ignore: plan.current_ignore.patterns.clone(),
            }),
        ),
    };
    // Scoped aborts may undo recorded writes; skip rows blocked by boundaries.
    let skipped_writes =
        if ctx.target.as_ref().is_some_and(|target| {
            target.scope.is_some() && target.verb != crate::describe::VERB_TAKE
        }) {
            plan.skipped_writes()
        } else {
            Default::default()
        };
    let (planned_deletes, planned_writes) =
        resolved_intent_paths(plan, apfs, names, &skipped_writes)?;
    Ok(RestoreIntent {
        phase: RestorePhase::Rescued,
        root: authority.root_real().to_string_lossy().to_string(),
        root_id,
        rescue_ref,
        rescue_head,
        announced: crate::describe::AnnouncedTotals {
            count: announcement.count(),
            total_bytes: announcement.total_bytes(),
            overwrite_count: announcement.overwrite_count(),
            overwrite_bytes: announcement.overwrite_bytes(),
        },
        confirmed_unusual: token.confirmed_unusual,
        unusual_reasons: assessment.reasons.iter().map(|(c, _)| c.clone()).collect(),
        planned_deletes,
        planned_writes,
        plan_digest: Some(token.plan_digest.clone()),
        started_at: now_iso(),
        finished_at: None,
        lineage,
    })
}

fn resolved_intent_paths(
    plan: &super::RestorePlan,
    apfs: Option<&super::apfs::Bindings>,
    names: &mut NameResolver<'_>,
    excluded_writes: &HashSet<&str>,
) -> Result<(Vec<String>, Vec<String>), CheckpointError> {
    if let Some(bindings) = apfs {
        let deletes = plan
            .delete_paths
            .iter()
            .map(|path| bindings.delete_spelling(path).to_string())
            .collect();
        let writes = plan
            .entries
            .iter()
            .map(ManifestEntry::path)
            .filter(|path| !excluded_writes.contains(path))
            .map(|path| bindings.write_spelling(path).to_string())
            .collect();
        return Ok((deletes, writes));
    }
    let all_skipped = plan.skipped_writes();
    let mut deletes = Vec::with_capacity(plan.delete_paths.len());
    for path in &plan.delete_paths {
        deletes.push(names.resolve(path)?.path);
    }
    let doomed: HashSet<&str> = deletes.iter().map(String::as_str).collect();
    let mut writes = Vec::with_capacity(plan.entries.len());
    for path in plan
        .entries
        .iter()
        .map(ManifestEntry::path)
        .filter(|path| !excluded_writes.contains(path))
    {
        if all_skipped.contains(path) {
            writes.push(path.to_string());
        } else {
            writes.push(names.resolve_for_write(path, &doomed)?.path);
        }
    }
    Ok((deletes, writes))
}

impl crate::RescueIdentityBudget {
    /// Placeholders whose encoded lengths cover the longest possible values.
    /// The nullable fields reserve at least the width of `null`, and the
    /// reference stands for a real rescue (the largest lineage adds a note).
    pub(super) fn largest_note(self) -> RescueNote {
        let placeholder = |width: usize, minimum: usize| {
            let limit = checkpoint_fs::ByteBudget::RESTORE_INTENT.bytes as usize;
            "x".repeat(width.clamp(minimum, limit) - 2)
        };
        RescueNote {
            rescue_ref: placeholder(self.reference, 3),
            rescue_head: Some(placeholder(self.head, 4)),
            rescue_id: Some(placeholder(self.id, 4)),
        }
    }

    pub(super) fn check_note(self, note: &RescueNote) -> Result<(), CheckpointError> {
        let encoded_len = |value: Option<&str>| {
            let json = value.map_or(
                checkpoint_format::JsonValue::Null,
                checkpoint_format::JsonValue::from,
            );
            checkpoint_format::stringify_json(&json).map(|text| text.len())
        };
        for (field, value, limit) in [
            (
                "rescue_ref",
                Some(note.rescue_ref.as_str()),
                self.reference.max(3),
            ),
            ("rescue_head", note.rescue_head.as_deref(), self.head.max(4)),
            ("rescue_id", note.rescue_id.as_deref(), self.id.max(4)),
        ] {
            if encoded_len(value)? > limit {
                return Err(refuse(
                    "restore/rescue-identity-out-of-budget",
                    format!(
                        "the rescue sink returned {field} larger than its declared intent bound"
                    ),
                    JsonObject::from([("field", checkpoint_format::JsonValue::from(field))]),
                ));
            }
        }
        Ok(())
    }
}

/// Say, on a failure that came after the rescue was taken, where the rescue is.
/// The message gains one sentence and the detail gains `rescue_ref` and
/// `rescue_head`; nothing else about the error changes. A directory that held
/// nothing has no rescue, and says nothing.
pub(super) fn name_the_rescue(
    mut error: CheckpointError,
    witnessed: &super::admission::WitnessedRescue,
    superseding: bool,
) -> CheckpointError {
    if witnessed.ref_ == crate::NOTHING_TO_RESCUE || witnessed.ref_.is_empty() {
        return error;
    }
    let head = witnessed.head.as_deref().filter(|h| !h.is_empty());
    let saved = match head {
        Some(head) => format!("head \"{head}\" (checkpoint {})", witnessed.ref_),
        None => format!("checkpoint {}", witnessed.ref_),
    };
    let kept = if superseding {
        " It is kept, and listed in the interrupted-restore record, so `--abort` still goes back \
         to the tree before the first restore."
    } else {
        ""
    };
    // The error's own sentence may or may not end with a full stop.
    let said = error.message.trim_end();
    let stop = if said.ends_with(['.', '!', '?']) {
        ""
    } else {
        "."
    };
    error.message = format!(
        "{said}{stop} This attempt had already saved the tree as it was just before it began on {saved}.{kept}"
    );
    error.detail.set(
        "rescue_ref",
        checkpoint_format::JsonValue::from(witnessed.ref_.as_str()),
    );
    if let Some(head) = head {
        error
            .detail
            .set("rescue_head", checkpoint_format::JsonValue::from(head));
    }
    error
}

#[cfg(test)]
mod name_the_rescue_tests {
    use super::*;

    fn rescued() -> super::super::admission::WitnessedRescue {
        super::super::admission::WitnessedRescue {
            ref_: "pre-load-1022@abcd1234".to_string(),
            head: Some("pre-load-1022".to_string()),
            id: None,
            digests: crate::RescueDigests::empty(),
            extra_required_paths: Vec::new(),
            rescue_bindings: Vec::new(),
            coverage_paths: Vec::new(),
        }
    }

    fn error(message: &str) -> CheckpointError {
        checkpoint_format::error::refusal("restore/test", message, JsonObject::new())
    }

    /// PR #4 review 2, item 4: a sentence that does not end in a full stop got
    /// "...carries on This attempt..." glued on.
    #[test]
    fn the_added_sentence_starts_a_new_sentence() {
        for message in ["it stops here", "it stops here.", "it stops here. "] {
            let said = name_the_rescue(error(message), &rescued(), false).message;
            assert!(
                said.starts_with("it stops here. This attempt had already saved the tree"),
                "{message:?} -> {said:?}"
            );
            assert!(!said.contains(".."), "{said:?}");
            assert!(
                said.contains("head \"pre-load-1022\" (checkpoint pre-load-1022@abcd1234)"),
                "{said:?}"
            );
        }
        let said = name_the_rescue(error("why?"), &rescued(), true).message;
        assert!(said.starts_with("why? This attempt"), "{said:?}");
        assert!(said.contains("`--abort` still goes back"), "{said:?}");
    }

    #[test]
    fn nothing_to_rescue_says_nothing() {
        let mut none = rescued();
        none.ref_ = crate::NOTHING_TO_RESCUE.to_string();
        assert_eq!(
            name_the_rescue(error("it stops here"), &none, false).message,
            "it stops here"
        );
    }
}

#[cfg(test)]
mod non_apfs_required_tests;
