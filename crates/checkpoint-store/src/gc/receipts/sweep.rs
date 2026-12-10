//! Durable decisions, survivor-pack replacement and witnessed object sweeping.

use super::{
    line, pack_transition_rel, transition_rel, valid_run, write_plain, write_rows, SweptLog,
    RECEIPT_BUDGET,
};
use crate::gc::plan::{Candidate, CollectionPlan};
use checkpoint_format::error::refusal;
use checkpoint_format::{iso_ms_utc, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{PlatformRootedDir, PublishOptions};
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
    let rows: Vec<_> = drops
        .iter()
        .map(|(&pack, drop)| {
            let mut dropped: Vec<_> = drop
                .iter()
                .map(checkpoint_cas::pack::hex_from_raw)
                .collect();
            dropped.sort();
            pack_decision(run, &plan.packs[pack].name, dropped)
        })
        .collect();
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

/// Phase B: move each old pack to its durable transition name and finish it
/// (atomically swap a fresh 0-byte marker over the staged name). Returns the
/// packs actually removed by this run.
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
        authority.finish_staged_removal(&staged)?;
        removed.insert(pack);
        crate::seam::crash_point("gc:pack-old-removed-rows-unwritten");
    }
    Ok(removed)
}

fn pack_decision(run: &str, pack: &str, dropped: Vec<String>) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-pack")),
        ("run", JsonValue::from(run)),
        ("pack", JsonValue::from(pack)),
        (
            "dropped",
            JsonValue::Array(dropped.into_iter().map(JsonValue::from).collect()),
        ),
    ]))
}

fn swept_row(run: &str, row: &Candidate, present: bool, at: &str) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-swept")),
        ("run", JsonValue::from(run)),
        ("kind", JsonValue::from(row.kind.as_str())),
        ("id", JsonValue::from(row.id.as_str())),
        ("bytes", number_u64(row.bytes)),
        ("present", JsonValue::Bool(present)),
        ("at", JsonValue::from(at)),
    ]))
}

fn object_identity(row: &Candidate) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("kind", JsonValue::from(row.kind.as_str())),
        ("id", JsonValue::from(row.id.as_str())),
    ]))
}

/// Reserve a bounded batch before publishing replacements or removing files.
/// The combined reservation covers the decision and progress files, one pack
/// decision per membership (coalescing can only shrink it), and the run summary
/// even if every candidate was already absent. Reserve a second progress row
/// for recovery of each decision whose interrupted sweep left a marker.
fn bounded_decisions(
    run: &str,
    plan: &mut CollectionPlan,
    receipt_path: &str,
    resurrected: &[JsonValue],
    limit: usize,
) -> Result<(Vec<u8>, usize, usize), CheckpointError> {
    use checkpoint_history::ObjectKind;

    // The fixed summary fields contain short keys, counts, and a timestamp;
    // reserve variable-length strings and arrays separately.
    let fixed = 2048usize
        .saturating_add(run.len())
        .saturating_add(line(JsonValue::from(receipt_path))?.len())
        .saturating_add(line(JsonValue::Array(resurrected.to_vec()))?.len());
    let budget_refusal = || {
        refusal(
            "gc/cannot-assess",
            "the sweep cannot reserve enough space for a readable receipt batch",
            JsonObject::from([
                ("reason", JsonValue::from("receipt-budget")),
                ("limit_bytes", number_u64(limit as u64)),
            ]),
        )
    };
    let mut remaining = limit.checked_sub(fixed).ok_or_else(budget_refusal)?;
    let address = "0".repeat(64);
    let pack_cost = line(pack_decision(run, &address, vec![address.clone()]))?.len();
    let longest_time = iso_ms_utc(i64::MIN);
    let indexed = || plan.collectable.iter().enumerate();
    // Finish the record batch before taking any blobs, including across runs.
    let candidates = indexed()
        .filter(|(_, row)| row.kind == ObjectKind::Record)
        .chain(indexed().filter(|(_, row)| row.kind == ObjectKind::Blob));
    let mut admitted = Vec::new();
    for (index, row) in candidates {
        let bytes = line(decision(run, row))?;
        let progress = line(swept_row(run, row, false, &longest_time))?.len();
        let cost = bytes
            .len()
            .saturating_add(progress.saturating_mul(2))
            .saturating_add(line(object_identity(row))?.len())
            .saturating_add(pack_cost.saturating_mul(row.packed.len()));
        let Some(left) = remaining.checked_sub(cost) else {
            break;
        };
        remaining = left;
        admitted.push((index, bytes));
    }
    let deferred = plan.collectable.len() - admitted.len();
    if admitted.is_empty() && deferred != 0 {
        return Err(budget_refusal());
    }
    admitted.sort_unstable_by_key(|(index, _)| *index);
    let mut decisions = Vec::new();
    if deferred == 0 {
        for (_, bytes) in admitted {
            decisions.extend(bytes);
        }
    } else {
        let mut index = 0;
        let mut admitted = admitted.into_iter().peekable();
        plan.collectable.retain(|_| {
            let keep = admitted.peek().is_some_and(|(i, _)| *i == index);
            if keep {
                decisions.extend(admitted.next().expect("peeked above").1);
            }
            index += 1;
            keep
        });
        plan.collectable_bytes = plan.collectable.iter().map(|row| row.bytes as f64).sum();
    }

    // These rows authorize no removal. The report still includes every
    // withheld object when the durable file only has room for some of them.
    let mut omitted = 0;
    for (index, row) in plan.withheld.iter().enumerate() {
        let bytes = line(JsonValue::Object(JsonObject::from([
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
        ])))?;
        let Some(left) = remaining.checked_sub(bytes.len()) else {
            omitted = plan.withheld.len() - index;
            break;
        };
        remaining = left;
        decisions.extend(bytes);
    }
    Ok((decisions, deferred, omitted))
}

pub(crate) fn sweep(
    authority: &PlatformRootedDir,
    root: &Path,
    run: &str,
    plan: &mut CollectionPlan,
    resurrected: &[JsonValue],
    now: impl Fn() -> f64,
) -> Result<JsonObject, CheckpointError> {
    let limit = RECEIPT_BUDGET.bytes as usize;
    let limit = checkpoint_format::seam::test_gc_receipt_limit()
        .map_or(limit, |test_limit| limit.min(test_limit));
    sweep_with_limit(authority, root, run, plan, resurrected, now, limit)
}

fn sweep_with_limit(
    authority: &PlatformRootedDir,
    root: &Path,
    run: &str,
    plan: &mut CollectionPlan,
    resurrected: &[JsonValue],
    now: impl Fn() -> f64,
    limit: usize,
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
    let decisions_rel = format!("{run_dir}/decisions.jsonl");
    let receipt_path = root.join(&decisions_rel).to_string_lossy().into_owned();
    let (decisions, deferred, omitted_withheld) =
        bounded_decisions(run, plan, &receipt_path, resurrected, limit)?;
    super::ensure_run_dir(authority, &run_dir)?;
    authority.ensure_dir_all(&format!("{run_dir}/removals"))?;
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
                authority.finish_staged_removal(&staged)?;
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
            absent.push(object_identity(row));
        }
        let progress = swept_row(run, row, present, &iso_ms_utc(now() as i64));
        swept_log.append(progress)?;
    }
    swept_log.finish()?;
    crate::seam::crash_point("gc:sweep-done-run-unclosed");
    plan.swept = true;
    let mut outcome = JsonObject::from([
        ("run", JsonValue::from(run)),
        ("armed", JsonValue::Bool(true)),
        ("swept", JsonValue::Bool(true)),
        ("swept_objects", number_u64(swept_objects)),
        ("swept_bytes", number_f64(swept_bytes)),
        ("already_absent", JsonValue::Array(absent)),
        ("receipts", JsonValue::from(receipt_path)),
        (
            "announced_objects",
            number_u64(plan.collectable.len() as u64),
        ),
        ("announced_bytes", number_f64(plan.collectable_bytes)),
        ("resurrected", JsonValue::Array(resurrected.to_vec())),
    ]);
    if deferred != 0 {
        outcome.set("deferred_objects", number_u64(deferred as u64));
    }
    if omitted_withheld != 0 {
        outcome.set(
            "withheld_receipts_omitted",
            number_u64(omitted_withheld as u64),
        );
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::plan;
    use checkpoint_history::{ObjectKind, ReachableSet};

    #[test]
    fn bounded_sweep_reports_withheld_receipts_it_could_not_write() {
        let root = std::env::temp_dir().join(format!("ckpt-withheld-cap-{}", std::process::id()));
        let shard = root.join("objects").join("bb");
        std::fs::create_dir_all(&shard).unwrap();
        let blobs = (1..=3)
            .map(|i| shard.join(format!("bb{i:062x}")))
            .collect::<Vec<_>>();
        for blob in &blobs {
            std::fs::write(blob, b"young blob").unwrap();
        }
        let authority = PlatformRootedDir::open(&root).unwrap();
        let now = || 4_102_444_800_000.0;
        let mark = ReachableSet {
            records: 0,
            objects: Vec::new(),
            roots: Vec::new(),
        };
        // Planned at the real clock, the blobs just written are inside the
        // grace window and are withheld.
        let written = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as f64;
        let mut plan = plan::build(&authority, &root, &mark, JsonObject::new(), written).unwrap();
        assert_eq!(plan.withheld.len(), 3);
        assert!(plan.collectable.is_empty());

        let run = "withheld";
        let run_dir = root.join("gc").join(run);
        let decisions = run_dir.join("decisions.jsonl");
        let fixed = 2048
            + run.len()
            + line(JsonValue::from(decisions.to_string_lossy().as_ref()))
                .unwrap()
                .len()
            + line(JsonValue::Array(vec![])).unwrap().len();
        let outcome = sweep_with_limit(&authority, &root, run, &mut plan, &[], now, fixed).unwrap();
        assert_eq!(
            outcome.get("withheld_receipts_omitted"),
            Some(&JsonValue::Int(3))
        );
        assert_eq!(outcome.get("swept_objects"), Some(&JsonValue::Int(0)));
        assert_eq!(plan.withheld.len(), 3);
        assert!(blobs.iter().all(|path| path.is_file()));
        assert!(std::fs::read(decisions).unwrap().is_empty());
        let done =
            checkpoint_format::parse_json_bytes(&std::fs::read(run_dir.join("done.json")).unwrap())
                .unwrap();
        assert_eq!(
            done.as_object().unwrap().get("withheld_receipts_omitted"),
            outcome.get("withheld_receipts_omitted")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_receipt_budget_bounds_removals_and_a_fresh_run_continues() {
        let root = std::env::temp_dir().join(format!("ckpt-gc-receipt-cap-{}", std::process::id()));
        std::fs::create_dir_all(root.join("records").join("aa")).unwrap();
        std::fs::create_dir_all(root.join("objects").join("bb")).unwrap();
        let record_id = "a".repeat(64);
        let blob_id = "b".repeat(64);
        let record = root.join(format!("records/aa/{record_id}.json"));
        let blob = root.join(format!("objects/bb/{blob_id}"));
        std::fs::write(&record, b"orphan record").unwrap();
        std::fs::write(&blob, [42; 512]).unwrap();
        let authority = PlatformRootedDir::open(&root).unwrap();
        let now = || 4_102_444_800_000.0;
        let mark = ReachableSet {
            records: 0,
            objects: Vec::new(),
            roots: Vec::new(),
        };
        let build = || plan::build(&authority, &root, &mark, JsonObject::new(), now()).unwrap();
        let mut first = build();
        assert_eq!(
            first.collectable[0].kind,
            ObjectKind::Blob,
            "larger blob is displayed first"
        );

        let tiny = sweep_with_limit(&authority, &root, "no-room", &mut first, &[], now, 1024);
        assert_eq!(tiny.unwrap_err().code, "gc/cannot-assess");
        assert!(record.exists() && blob.exists());
        assert!(!root.join("gc").join("no-room").exists());

        let limit = 3200;
        let outcome =
            sweep_with_limit(&authority, &root, "run-one", &mut first, &[], now, limit).unwrap();
        assert_eq!(outcome.get("swept_objects"), Some(&JsonValue::Int(1)));
        assert_eq!(outcome.get("deferred_objects"), Some(&JsonValue::Int(1)));
        assert_eq!(first.collectable[0].kind, ObjectKind::Record);
        assert!(!record.exists());
        assert!(blob.exists());
        let receipts = checkpoint_integrity::receipts::StoreFs::open(&root);
        let gone = |kind, id| {
            checkpoint_integrity::receipts::explain_missing_object(&receipts, &root, kind, id)
        };
        assert_eq!(
            gone("record", &record_id).state,
            checkpoint_integrity::receipts::GONE_RETIRED
        );

        let outcome =
            sweep_with_limit(&authority, &root, "run-two", &mut build(), &[], now, limit).unwrap();
        assert_eq!(outcome.get("swept_objects"), Some(&JsonValue::Int(1)));
        assert!(outcome.get("deferred_objects").is_none());
        assert!(!blob.exists());
        assert_eq!(
            gone("blob", &blob_id).state,
            checkpoint_integrity::receipts::GONE_RETIRED
        );
        for run in ["run-one", "run-two"] {
            for file in ["decisions.jsonl", "swept.jsonl", "done.json"] {
                let bytes = std::fs::read(root.join("gc").join(run).join(file)).unwrap();
                assert!(bytes.len() <= limit, "{run}/{file}");
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}
