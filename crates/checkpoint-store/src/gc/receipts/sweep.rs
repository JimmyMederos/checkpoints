//! Durable decisions, survivor-pack replacement and witnessed object sweeping.

use super::{
    line, pack_transition_rel, transition_rel, valid_run, write_plain, write_rows, SweptLog,
};
use crate::gc::plan::{Candidate, CollectionPlan};
use checkpoint_format::error::refusal;
use checkpoint_format::{iso_ms_utc, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{PlatformRootedDir, PublishOptions, StagedRemoval, StagedRemovalOutcome};
use std::path::Path;

fn decision(run: &str, row: &Candidate) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-decision")),
        ("run", JsonValue::from(run)),
        ("kind", JsonValue::from(row.kind.as_str())),
        ("id", JsonValue::from(row.id.as_str())),
        ("bytes", number_u64(row.bytes)),
        ("age_ms", number_f64(row.age_ms)),
        ("verdict", JsonValue::from("collectable")),
        (
            "reason",
            JsonValue::from("unreferenced by any root, and older than the grace window"),
        ),
        ("swept", JsonValue::Bool(false)),
    ]))
}

fn number_u64(value: u64) -> JsonValue {
    if value <= 9_007_199_254_740_991 {
        JsonValue::Int(value as i64)
    } else {
        JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(value as f64).unwrap())
    }
}

fn number_f64(value: f64) -> JsonValue {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if value.fract() == 0.0 && (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&value) {
        JsonValue::Int(value as i64)
    } else {
        JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(value).unwrap())
    }
}

/// For each pack holding a collectable object, the set of hashes to drop
/// from it (every collectable object loses EVERY copy).
fn pack_drop_sets(
    plan: &CollectionPlan,
) -> std::collections::BTreeMap<usize, std::collections::HashSet<checkpoint_cas::pack::RawHash>> {
    let mut drops: std::collections::BTreeMap<usize, std::collections::HashSet<_>> =
        Default::default();
    for row in &plan.collectable {
        if row.packed.is_empty() {
            continue;
        }
        let Some(raw) = checkpoint_cas::pack::raw_from_hex(&row.id) else {
            continue;
        };
        for &pack in &row.packed {
            drops.entry(pack).or_default().insert(raw);
        }
    }
    drops
}

/// Phase A: durable replacement packs of the survivors, after a durable
/// `packs.jsonl` naming the packs this run will remove (so a crash leaves a
/// recoverable, explained run).
fn rewrite_affected_packs(
    authority: &PlatformRootedDir,
    root: &Path,
    run: &str,
    plan: &CollectionPlan,
    drops: &std::collections::BTreeMap<
        usize,
        std::collections::HashSet<checkpoint_cas::pack::RawHash>,
    >,
) -> Result<(), CheckpointError> {
    if drops.is_empty() {
        return Ok(());
    }
    let mut rows = Vec::new();
    for (&pack, drop) in drops {
        let mut dropped: Vec<String> = drop
            .iter()
            .map(checkpoint_cas::pack::hex_from_raw)
            .collect();
        dropped.sort();
        rows.push(JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-pack")),
            ("run", JsonValue::from(run)),
            ("pack", JsonValue::from(plan.packs[pack].name.as_str())),
            (
                "dropped",
                JsonValue::Array(dropped.into_iter().map(JsonValue::from).collect()),
            ),
        ])));
    }
    write_rows(authority, &format!("gc/{run}/packs.jsonl"), &rows)?;
    let publisher = crate::publish::Publisher::open(root)?;
    if publisher.rooted().identity() != authority.identity() {
        return Err(refusal(
            "fs/root-identity-changed",
            "the store root changed while GC prepared its pack rewrite",
            JsonObject::from([("path", JsonValue::from(root.display().to_string()))]),
        ));
    }
    for (&pack, drop) in drops {
        authority.revalidate_binding()?;
        let planned = &plan.packs[pack];
        match publisher.rewrite_pack_without(&planned.file, drop)? {
            crate::publish::Rewrite::Corrupt(hash) => {
                return Err(refusal(
                    "gc/cannot-assess",
                    format!(
                        "refusing to rewrite pack {}: surviving object {hash} fails its rehash",
                        planned.name
                    ),
                    JsonObject::from([
                        ("reason", JsonValue::from("pack-entry-corrupt")),
                        ("pack", JsonValue::from(planned.name.as_str())),
                        ("hash", JsonValue::from(hash)),
                        (
                            "recover",
                            JsonValue::from(
                                "run `verify`; repair or remove the damaged object, then re-run",
                            ),
                        ),
                    ]),
                ));
            }
            crate::publish::Rewrite::Replaced | crate::publish::Rewrite::Emptied => {}
        }
    }
    crate::seam::crash_point("gc:pack-replacements-durable-old-present");
    Ok(())
}

/// Finish a staged GC removal transition. When the inode had other hard links
/// (`StagedRemovalOutcome::Unlinked`), only the staged name was removed so the
/// shared inode stays intact; place a fresh 0-byte marker on a new inode at
/// `staged_rel` so crash recovery and receipt pruning stay identical to the
/// single-link path.
fn finish_gc_transition(
    authority: &PlatformRootedDir,
    staged_rel: &str,
    staged: StagedRemoval,
) -> Result<(), CheckpointError> {
    let outcome = authority.finish_staged_removal_outcome(&staged)?;
    drop(staged);
    if outcome == StagedRemovalOutcome::Unlinked
        && authority
            .create_file_exclusive_durable(staged_rel, b"")?
            .is_none()
    {
        return Err(refusal(
            "fs/removal-transition-exists",
            format!("refusing to overwrite unexpected entry at finished transition {staged_rel:?}"),
            JsonObject::from([("path", JsonValue::from(staged_rel))]),
        ));
    }
    Ok(())
}

/// Phase B: move each old pack to its durable transition name and finish it
/// (truncate a sole link, or unlink a shared link and leave a fresh 0-byte
/// marker). Returns the packs actually removed by this run.
fn remove_old_packs(
    authority: &PlatformRootedDir,
    run: &str,
    plan: &CollectionPlan,
    drops: &std::collections::BTreeMap<
        usize,
        std::collections::HashSet<checkpoint_cas::pack::RawHash>,
    >,
) -> Result<std::collections::HashSet<usize>, CheckpointError> {
    let mut removed = std::collections::HashSet::new();
    for &pack in drops.keys() {
        authority.revalidate_binding()?;
        let planned = &plan.packs[pack];
        let staged_rel = pack_transition_rel(run, &planned.name);
        let Some(staged) =
            authority.stage_witnessed_removal(&planned.rel, &staged_rel, &planned.witness)?
        else {
            continue;
        };
        crate::seam::pause_point("gc:transition-staged-before-unlink");
        crate::seam::crash_point("gc:pack-old-staged-unfinished");
        if let Err(error) = authority.revalidate_binding() {
            authority.restore_staged_removal(&planned.rel, &staged_rel, &staged)?;
            return Err(error);
        }
        finish_gc_transition(authority, &staged_rel, staged)?;
        removed.insert(pack);
        crate::seam::crash_point("gc:pack-old-removed-rows-unwritten");
    }
    Ok(removed)
}

pub(crate) fn sweep(
    authority: &PlatformRootedDir,
    root: &Path,
    run: &str,
    plan: &mut CollectionPlan,
    resurrected: &[JsonValue],
    now: fn() -> f64,
) -> Result<JsonObject, CheckpointError> {
    if !valid_run(run) {
        return Err(refusal(
            "gc/bad-run-id",
            format!("a sweep run id must be a plain identifier, got {run:?}"),
            JsonObject::from([("run", JsonValue::from(run))]),
        ));
    }
    authority.revalidate_binding()?;
    let run_dir = format!("gc/{run}");
    // The run directory may already exist (head closing opens it first), but
    // a run that already wrote its sweep receipts is a reused id.
    for sealed in ["decisions.jsonl", "swept.jsonl", "done.json"] {
        if authority
            .metadata(&format!("{run_dir}/{sealed}"))?
            .is_some()
        {
            return Err(refusal(
                "gc/receipt-run-exists",
                format!("refusing to reuse GC run id {run:?}: {sealed} already exists"),
                JsonObject::from([("run", JsonValue::from(run))]),
            ));
        }
    }
    super::ensure_run_dir(authority, &run_dir)?;
    authority.ensure_dir_all(&format!("{run_dir}/removals"))?;
    let mut decisions = Vec::new();
    for row in &plan.collectable {
        decisions.extend(line(decision(run, row))?);
    }
    for row in &plan.withheld {
        decisions.extend(line(JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-decision")),
            ("run", JsonValue::from(run)),
            ("kind", JsonValue::from(row.kind.as_str())),
            ("id", JsonValue::from(row.id.as_str())),
            ("bytes", number_u64(row.bytes)),
            ("age_ms", number_f64(row.age_ms)),
            ("verdict", JsonValue::from("withheld")),
            (
                "reason",
                JsonValue::from("unreferenced but inside the grace window; a save in flight is indistinguishable from an abandoned one by reachability alone"),
            ),
            ("swept", JsonValue::Bool(false)),
        ])))?);
    }
    let decisions_rel = format!("{run_dir}/decisions.jsonl");
    authority.durable_write(&decisions_rel, &decisions, PublishOptions::DURABLE)?;
    crate::seam::crash_point("gc:receipts-written-nothing-swept");

    // PACKED objects: replacement packs of the survivors are made durable
    // BEFORE any destructive step (a refusal on a damaged survivor leaves
    // the store as it was, plus harmless duplicate packs); the old packs
    // are removed after the records, below, through the same witnessed,
    // staged, recoverable protocol as loose objects.
    let drops = pack_drop_sets(plan);
    rewrite_affected_packs(authority, root, run, plan, &drops)?;

    let mut ordered: Vec<&Candidate> = plan.collectable.iter().collect();
    ordered.sort_by(|a, b| {
        let rank = |kind| {
            if kind == checkpoint_history::ObjectKind::Record {
                0
            } else {
                1
            }
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.id.encode_utf16().cmp(b.id.encode_utf16()))
    });
    let mut records_remaining = ordered
        .iter()
        .filter(|row| row.kind == checkpoint_history::ObjectKind::Record)
        .count();
    let mut swept_objects = 0_u64;
    let mut swept_bytes = 0.0_f64;
    let mut absent = Vec::new();
    let mut swept_log = SweptLog::new(authority, &run_dir);
    let mut removed_packs: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut packs_removed = false;
    for row in ordered {
        authority.revalidate_binding()?;
        if !packs_removed && row.kind == checkpoint_history::ObjectKind::Blob {
            // Every record is gone; the old packs may go now.
            packs_removed = true;
            removed_packs = remove_old_packs(authority, run, plan, &drops)?;
        }
        let staged_rel = transition_rel(run, row.kind.as_str(), &row.id);
        let mut present = false;
        if let Some(observed) = &row.observed {
            // The descriptor lives only for this one removal.
            let staged = match authority.witness_observed(&row.rel, observed)? {
                Some(witness) => {
                    authority.stage_witnessed_removal(&row.rel, &staged_rel, &witness)?
                }
                None => None,
            };
            present = staged.is_some();
            if let Some(staged) = staged {
                crate::seam::pause_point("gc:transition-staged-before-unlink");
                if let Err(error) = authority.revalidate_binding() {
                    authority.restore_staged_removal(&row.rel, &staged_rel, &staged)?;
                    return Err(error);
                }
                finish_gc_transition(authority, &staged_rel, staged)?;
            }
        }
        present |= row.packed.iter().any(|pack| removed_packs.contains(pack));
        if row.kind == checkpoint_history::ObjectKind::Record {
            records_remaining -= 1;
            if records_remaining == 0 {
                crate::seam::crash_point("gc:records-deleted-blobs-pending");
            }
        }
        crate::seam::crash_point("gc:blob-deleted-index-unwritten");
        if present {
            swept_objects += 1;
            swept_bytes += row.bytes as f64;
        } else {
            absent.push(JsonValue::Object(JsonObject::from([
                ("kind", JsonValue::from(row.kind.as_str())),
                ("id", JsonValue::from(row.id.as_str())),
            ])));
        }
        let progress = JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-swept")),
            ("run", JsonValue::from(run)),
            ("kind", JsonValue::from(row.kind.as_str())),
            ("id", JsonValue::from(row.id.as_str())),
            ("bytes", number_u64(row.bytes)),
            ("present", JsonValue::Bool(present)),
            ("at", JsonValue::from(iso_ms_utc(now() as i64))),
        ]));
        swept_log.append(progress)?;
    }
    swept_log.finish()?;
    crate::seam::crash_point("gc:sweep-done-run-unclosed");
    plan.swept = true;
    let outcome = JsonObject::from([
        ("run", JsonValue::from(run)),
        ("armed", JsonValue::Bool(true)),
        ("swept", JsonValue::Bool(true)),
        ("swept_objects", number_u64(swept_objects)),
        ("swept_bytes", number_f64(swept_bytes)),
        ("already_absent", JsonValue::Array(absent)),
        (
            "receipts",
            JsonValue::from(root.join(&decisions_rel).to_string_lossy().as_ref()),
        ),
        (
            "announced_objects",
            number_u64(plan.collectable.len() as u64),
        ),
        ("announced_bytes", number_f64(plan.collectable_bytes)),
        ("resurrected", JsonValue::Array(resurrected.to_vec())),
    ]);
    let mut done = JsonObject::from([("record_type", JsonValue::from("checkpoint-gc-run"))]);
    for (key, value) in outcome.iter() {
        done.set(key, value.clone());
    }
    done.set("finished_at", JsonValue::from(iso_ms_utc(now() as i64)));
    write_plain(
        authority,
        &format!("{run_dir}/done.json"),
        JsonValue::Object(done),
    )?;
    Ok(outcome)
}
