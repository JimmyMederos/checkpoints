use std::path::Path;

use checkpoint_format::error::refusal;
use checkpoint_format::{
    iso_ms_utc, parse_plain_json, stringify_plain_json, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir, PublishOptions};
use checkpoint_history::ReachableSet;

use super::plan::{Candidate, CollectionPlan};

pub(crate) const RECEIPT_BUDGET: ByteBudget = ByteBudget::custom("gc-receipt", 64 * 1024 * 1024);

pub(crate) struct PendingRun {
    pub run: String,
    pub decisions: Vec<JsonObject>,
}

fn line(value: JsonValue) -> Result<Vec<u8>, CheckpointError> {
    let mut bytes = stringify_plain_json(&value)?.into_bytes();
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_plain(
    authority: &PlatformRootedDir,
    rel: &str,
    value: JsonValue,
) -> Result<(), CheckpointError> {
    authority.durable_write(rel, &line(value)?, PublishOptions::DURABLE)?;
    Ok(())
}

pub(crate) fn valid_run(run: &str) -> bool {
    !run.is_empty()
        && run
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Replace `rel` with exactly `rows` (one durable write).
pub(crate) fn write_rows(
    authority: &PlatformRootedDir,
    rel: &str,
    rows: &[JsonValue],
) -> Result<(), CheckpointError> {
    let mut bytes = Vec::new();
    for row in rows {
        bytes.extend(line(row.clone())?);
    }
    authority.durable_write(rel, &bytes, PublishOptions::DURABLE)?;
    Ok(())
}

/// Append one immutable row: read, extend, durably replace — the same
/// append law `swept.jsonl` has always used (a reader sees the file before
/// or after the row, never a torn middle).
pub(crate) fn append_row(
    authority: &PlatformRootedDir,
    rel: &str,
    row: JsonValue,
) -> Result<(), CheckpointError> {
    let mut bytes = authority
        .read_file_bounded(rel, RECEIPT_BUDGET)?
        .unwrap_or_default();
    bytes.extend(line(row)?);
    authority.durable_write(rel, &bytes, PublishOptions::DURABLE)?;
    Ok(())
}

/// A run id is minted once and never reused: refuse (before any effect)
/// when its directory already exists.
pub(crate) fn assert_run_free(
    authority: &PlatformRootedDir,
    run: &str,
) -> Result<(), CheckpointError> {
    if !valid_run(run) {
        return Err(refusal(
            "gc/bad-run-id",
            format!("a sweep run id must be a plain identifier, got {run:?}"),
            JsonObject::from([("run", JsonValue::from(run))]),
        ));
    }
    if authority.metadata(&format!("gc/{run}"))?.is_some() {
        return Err(refusal(
            "gc/receipt-run-exists",
            format!("refusing to reuse GC run id {run:?}: its receipt directory already exists"),
            JsonObject::from([("run", JsonValue::from(run))]),
        ));
    }
    Ok(())
}

pub(crate) fn new_run_id(now: f64) -> Result<String, CheckpointError> {
    let bytes = crate::rand::random_bytes(4)?;
    let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let digits: String = iso_ms_utc(now as i64)
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    Ok(format!("gc-{digits}-{suffix}"))
}

pub(crate) fn pending_runs(
    authority: &PlatformRootedDir,
) -> Result<Vec<PendingRun>, CheckpointError> {
    authority.revalidate_binding()?;
    let Some(mut entries) = authority.read_dir_bounded("gc", ByteBudget::DIR_ENTRIES)? else {
        return Ok(Vec::new());
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut pending = Vec::new();
    for entry in entries {
        if entry.kind != EntryKind::Dir {
            continue;
        }
        let run = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/bad-run-id",
                "a sweep run id must be a plain identifier, got a non-UTF-8 name",
                JsonObject::from([("run", JsonValue::Null)]),
            )
        })?;
        if !valid_run(run) {
            return Err(refusal(
                "gc/bad-run-id",
                format!("a sweep run id must be a plain identifier, got {run:?}"),
                JsonObject::from([("run", JsonValue::from(run))]),
            ));
        }
        let done = format!("gc/{run}/done.json");
        if authority
            .read_file_bounded(&done, RECEIPT_BUDGET)?
            .is_some()
        {
            continue;
        }
        let decisions_rel = format!("gc/{run}/decisions.jsonl");
        let mut decisions = Vec::new();
        if let Some(bytes) = authority.read_file_bounded(&decisions_rel, RECEIPT_BUDGET)? {
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::from([("path", JsonValue::from(decisions_rel.as_str()))]),
                )
            })?;
            for raw in text.lines().filter(|line| !line.trim().is_empty()) {
                let parsed = parse_plain_json(raw)?;
                let object = parsed.as_object().ok_or_else(|| {
                    refusal(
                        "json/bad-shape",
                        "a GC decision receipt row must be an object",
                        JsonObject::from([("path", JsonValue::from(decisions_rel.as_str()))]),
                    )
                })?;
                decisions.push(object.clone());
            }
        }
        pending.push(PendingRun {
            run: run.to_string(),
            decisions,
        });
    }
    Ok(pending)
}

pub(crate) fn resurrected(pending: &[PendingRun], marked: &ReachableSet) -> Vec<JsonValue> {
    let mut rows = Vec::new();
    for run in pending {
        for decision in &run.decisions {
            if decision.get("verdict").and_then(JsonValue::as_str) != Some("collectable") {
                continue;
            }
            let Some(kind) = decision.get("kind").and_then(JsonValue::as_str) else {
                continue;
            };
            let Some(id) = decision.get("id").and_then(JsonValue::as_str) else {
                continue;
            };
            if !marked
                .objects
                .iter()
                .any(|row| row.kind.as_str() == kind && row.id == id)
            {
                continue;
            }
            let mut row = JsonObject::from([
                ("run", JsonValue::from(run.run.as_str())),
                ("kind", JsonValue::from(kind)),
                ("id", JsonValue::from(id)),
            ]);
            if let Some(bytes) = decision.get("bytes") {
                row.set("bytes", bytes.clone());
            }
            rows.push(JsonValue::Object(row));
        }
    }
    rows
}

fn transition_rel(run: &str, kind: &str, id: &str) -> String {
    format!("gc/{run}/removals/{kind}-{id}")
}

fn canonical_rel(kind: &str, id: &str) -> Option<String> {
    match kind {
        "record" => checkpoint_format::RecordId::new(id)
            .ok()
            .map(|id| format!("records/{}/{}.json", id.shard(), id.as_str())),
        "blob" => checkpoint_format::ContentHash::new(id)
            .ok()
            .map(|id| format!("objects/{}/{}", id.shard(), id.as_str())),
        _ => None,
    }
}

pub(crate) fn recover_pending_transitions(
    authority: &PlatformRootedDir,
    pending: &[PendingRun],
) -> Result<(), CheckpointError> {
    let mut canonical_targets = std::collections::BTreeSet::new();
    let mut restore_plan: Vec<(String, Vec<u8>)> = Vec::new();
    for run in pending {
        let mut expected = std::collections::BTreeSet::new();
        for decision in &run.decisions {
            if decision.get("verdict").and_then(JsonValue::as_str) != Some("collectable") {
                continue;
            }
            let kind = decision
                .get("kind")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a collectable GC decision has no string kind",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
            let id = decision
                .get("id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a collectable GC decision has no string id",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
            let Some(canonical) = canonical_rel(kind, id) else {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a collectable GC decision names an invalid object",
                    JsonObject::from([
                        ("run", JsonValue::from(run.run.as_str())),
                        ("kind", JsonValue::from(kind)),
                        ("id", JsonValue::from(id)),
                    ]),
                ));
            };
            if !canonical_targets.insert(canonical) {
                return Err(refusal(
                    "gc/cannot-assess",
                    "pending GC decisions claim the same canonical target more than once",
                    JsonObject::from([
                        ("run", JsonValue::from(run.run.as_str())),
                        ("kind", JsonValue::from(kind)),
                        ("id", JsonValue::from(id)),
                    ]),
                ));
            }
            expected.insert(format!("{kind}-{id}"));
        }
        let removals_rel = format!("gc/{}/removals", run.run);
        if let Some(entries) = authority.read_dir_bounded(&removals_rel, ByteBudget::DIR_ENTRIES)? {
            for entry in entries {
                let name = entry.name.to_str().ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a pending GC transition has a non-UTF-8 name",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
                if entry.kind != EntryKind::File || !expected.contains(name) {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run contains an unexplained removal transition",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                            ("kind", JsonValue::from(entry.kind.describe())),
                        ]),
                    ));
                }
            }
        }
        for decision in &run.decisions {
            if decision.get("verdict").and_then(JsonValue::as_str) != Some("collectable") {
                continue;
            }
            let Some(kind) = decision.get("kind").and_then(JsonValue::as_str) else {
                continue;
            };
            let Some(id) = decision.get("id").and_then(JsonValue::as_str) else {
                continue;
            };
            let Some(rel) = canonical_rel(kind, id) else {
                continue;
            };
            let staged_rel = transition_rel(&run.run, kind, id);
            let Some(bytes) = authority.read_file_bounded(
                &staged_rel,
                match kind {
                    "record" => checkpoint_fs::ByteBudget::RECORD,
                    "blob" => checkpoint_fs::ByteBudget::FILES_CONTENT,
                    _ => continue,
                },
            )?
            else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            let valid = match kind {
                "blob" => checkpoint_format::sha256_hex(&bytes) == id,
                "record" => std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| checkpoint_format::records::decode_record(text).ok())
                    .is_some_and(|record| record.id().as_str() == id),
                _ => false,
            };
            if !valid {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a stranded removal transition does not match its claimed content address",
                    JsonObject::from([
                        ("kind", JsonValue::from(kind)),
                        ("id", JsonValue::from(id)),
                        ("path", JsonValue::from(staged_rel)),
                    ]),
                ));
            }
            crate::seam::pause_point("gc:transition-validated-before-restore");
            restore_plan.push((rel, bytes));
        }
        if let Some(entries) = authority.read_dir_bounded(&removals_rel, ByteBudget::DIR_ENTRIES)? {
            for entry in entries {
                let name = entry.name.to_str().ok_or_else(|| {
                    refusal(
                        "gc/cannot-assess",
                        "a pending GC transition has a non-UTF-8 name after recovery",
                        JsonObject::from([("run", JsonValue::from(run.run.as_str()))]),
                    )
                })?;
                if entry.kind != EntryKind::File || !expected.contains(name) {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "a pending GC run gained an unexplained removal transition during recovery",
                        JsonObject::from([
                            ("run", JsonValue::from(run.run.as_str())),
                            ("name", JsonValue::from(name)),
                        ]),
                    ));
                }
            }
        }
    }
    crate::seam::pause_point("gc:recovery-preflight-complete-before-publish");
    let mut publish_plan = Vec::new();
    for (rel, bytes) in restore_plan {
        if let Some(existing) = authority.witness_regular_file(&rel)? {
            let matches = existing
                .read_bounded(bytes.len() as u64)
                .is_ok_and(|found| found == bytes);
            if !matches {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a canonical recovery target already exists with conflicting bytes",
                    JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                ));
            }
        } else {
            publish_plan.push((rel, bytes));
        }
    }
    for (rel, bytes) in publish_plan {
        let (parent, name) = rel.rsplit_once('/').ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                "a recovery target has no canonical parent",
                JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
            )
        })?;
        authority
            .stage_publication("tmp", "gc-recover", &bytes, PublishOptions::DURABLE)?
            .promote_noreplace(parent, name, PublishOptions::DURABLE)
            .map_err(|error| {
                if is_already_exists_code(error.code) {
                    refusal(
                        "gc/cannot-assess",
                        "the canonical address was recreated during atomic GC recovery",
                        JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
                    )
                } else {
                    error
                }
            })?;
        crate::seam::pause_point("gc:recovery-target-published");
    }
    Ok(())
}

fn is_already_exists_code(code: &str) -> bool {
    matches!(
        code,
        "EEXIST" | "AlreadyExists" | "ERROR_FILE_EXISTS" | "ERROR_ALREADY_EXISTS"
    )
}

fn decision(run: &str, row: &Candidate) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("record_type", JsonValue::from("checkpoint-gc-decision")),
        ("run", JsonValue::from(run)),
        ("kind", JsonValue::from(row.kind.as_str())),
        ("id", JsonValue::from(row.id.as_str())),
        ("bytes", number_u64(row.bytes)),
        (
            "age_ms",
            JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(row.age_ms).unwrap()),
        ),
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
    authority.ensure_dir_all(&run_dir)?;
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
            (
                "age_ms",
                JsonValue::ApiNumber(checkpoint_format::ApiNumber::finite(row.age_ms).unwrap()),
            ),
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
    let progress_rel = format!("{run_dir}/swept.jsonl");
    for row in ordered {
        authority.revalidate_binding()?;
        let staged_rel = transition_rel(run, row.kind.as_str(), &row.id);
        let staged = authority.stage_witnessed_removal(&row.rel, &staged_rel, &row.witness)?;
        let present = staged.is_some();
        if let Some(staged) = staged {
            crate::seam::pause_point("gc:transition-staged-before-unlink");
            if let Err(error) = authority.revalidate_binding() {
                authority.restore_staged_removal(&row.rel, &staged_rel, &staged)?;
                return Err(error);
            }
            authority.finish_staged_removal(&staged)?;
        }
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
        append_row(authority, &progress_rel, progress)?;
    }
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

pub(crate) fn close_pending(
    authority: &PlatformRootedDir,
    pending: &PendingRun,
    superseded_by: &str,
    now: f64,
) -> Result<(), CheckpointError> {
    authority.revalidate_binding()?;
    write_plain(
        authority,
        &format!("gc/{}/done.json", pending.run),
        JsonValue::Object(JsonObject::from([
            ("record_type", JsonValue::from("checkpoint-gc-run")),
            ("run", JsonValue::from(pending.run.as_str())),
            ("armed", JsonValue::Null),
            ("swept", JsonValue::Bool(false)),
            ("superseded_by", JsonValue::from(superseded_by)),
            (
                "why",
                JsonValue::from("interrupted; its pending list was re-marked rather than replayed"),
            ),
            ("finished_at", JsonValue::from(iso_ms_utc(now as i64))),
        ])),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_run_id_is_never_reused() {
        let root = std::env::temp_dir().join(format!(
            "gc-run-reuse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("gc/gc_taken")).unwrap();
        let authority = checkpoint_fs::PlatformRootedDir::open(&root).unwrap();
        super::assert_run_free(&authority, "gc_fresh").unwrap();
        let err = super::assert_run_free(&authority, "gc_taken").unwrap_err();
        assert_eq!(err.code, "gc/receipt-run-exists");
        assert_eq!(
            err.detail.get("run"),
            Some(&checkpoint_format::JsonValue::from("gc_taken"))
        );
        // The sweep itself refuses a run whose receipts are already sealed,
        // even when the directory was opened by head closing first.
        std::fs::write(root.join("gc/gc_taken/decisions.jsonl"), b"").unwrap();
        let mut plan = super::CollectionPlan {
            collectable: Vec::new(),
            collectable_bytes: 0.0,
            withheld: Vec::new(),
            withheld_bytes: 0.0,
            kept_bytes: 0.0,
            kept_objects: 0,
            missing: Vec::new(),
            roots: Vec::new(),
            records_walked: 0,
            grace_ms: 0.0,
            journal: checkpoint_format::JsonObject::new(),
            swept: false,
        };
        let err = super::sweep(&authority, &root, "gc_taken", &mut plan, &[], || 0.0).unwrap_err();
        assert_eq!(err.code, "gc/receipt-run-exists");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn platform_no_replace_conflicts_share_one_gc_classification() {
        for code in [
            "EEXIST",
            "AlreadyExists",
            "ERROR_FILE_EXISTS",
            "ERROR_ALREADY_EXISTS",
        ] {
            assert!(super::is_already_exists_code(code));
        }
        assert!(!super::is_already_exists_code("EPERM"));
    }
}
