#[cfg(test)]
use super::plan::CollectionPlan;
use checkpoint_format::error::refusal;
use checkpoint_format::{
    iso_ms_utc, parse_plain_json, stringify_plain_json, CheckpointError, JsonObject, JsonValue,
};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir, PublishOptions};
use checkpoint_history::ReachableSet;

mod recovery;
mod sweep;
#[cfg(test)]
use recovery::is_already_exists_code;
pub(crate) use recovery::recover_pending_transitions;
pub(crate) use sweep::sweep;

pub(crate) const RECEIPT_BUDGET: ByteBudget = ByteBudget::custom("gc-receipt", 64 * 1024 * 1024);

pub(crate) struct PendingPack {
    pub name: String,
    /// Blob hashes this run planned to drop from `name` (empty on legacy
    /// `packs.jsonl` rows that did not carry `dropped`).
    pub dropped: Vec<String>,
}

pub(crate) struct PendingRun {
    pub run: String,
    pub decisions: Vec<JsonObject>,
    /// Packs this run meant to replace (`packs.jsonl`): each may be stranded
    /// under `removals/pack-<name>` by a crash.
    pub packs: Vec<PendingPack>,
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

pub(super) fn ensure_run_dir(
    authority: &PlatformRootedDir,
    run_dir: &str,
) -> Result<(), CheckpointError> {
    authority.ensure_dir_all(run_dir)?;
    #[cfg(unix)]
    sync_receipt_parents(authority)?;
    Ok(())
}

/// Make runs discoverable after a crash. A previous attempt may have left
/// either the run or gc/ itself visible before its entry reached disk.
#[cfg(unix)]
pub(super) fn sync_receipt_parents(authority: &PlatformRootedDir) -> Result<(), CheckpointError> {
    authority.sync_directory("gc")?;
    authority.sync_directory("")?;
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
        if !matches!(entry.kind, EntryKind::Dir | EntryKind::Unknown) {
            continue;
        }
        let run = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/bad-run-id",
                "a sweep run id must be a plain identifier, got a non-UTF-8 name",
                JsonObject::from([("run", JsonValue::Null)]),
            )
        })?;
        if entry.kind == EntryKind::Unknown {
            match authority.metadata(&format!("gc/{run}"))? {
                Some(meta) if meta.kind == EntryKind::Dir => {}
                Some(_) | None => continue,
            }
        }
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
        let packs_rel = format!("gc/{run}/packs.jsonl");
        let mut packs = Vec::new();
        if let Some(bytes) = authority.read_file_bounded(&packs_rel, RECEIPT_BUDGET)? {
            let text = std::str::from_utf8(&bytes).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::from([("path", JsonValue::from(packs_rel.as_str()))]),
                )
            })?;
            for raw in text.lines().filter(|line| !line.trim().is_empty()) {
                let parsed = parse_plain_json(raw)?;
                let object = parsed.as_object();
                let name = object
                    .and_then(|row| row.get("pack"))
                    .and_then(JsonValue::as_str)
                    .filter(|name| checkpoint_cas::pack::raw_from_hex(name).is_some())
                    .ok_or_else(|| {
                        refusal(
                            "gc/cannot-assess",
                            "a GC pack row does not name a pack",
                            JsonObject::from([("path", JsonValue::from(packs_rel.as_str()))]),
                        )
                    })?;
                let mut dropped = Vec::new();
                if let Some(raw_dropped) = object.and_then(|row| row.get("dropped")) {
                    let items = raw_dropped.as_array().ok_or_else(|| {
                        refusal(
                            "gc/cannot-assess",
                            "a GC pack row has a non-array dropped list",
                            JsonObject::from([("path", JsonValue::from(packs_rel.as_str()))]),
                        )
                    })?;
                    for item in items {
                        let hash = item
                            .as_str()
                            .filter(|h| checkpoint_cas::pack::raw_from_hex(h).is_some())
                            .ok_or_else(|| {
                                refusal(
                                    "gc/cannot-assess",
                                    "a GC pack row dropped list contains an invalid blob hash",
                                    JsonObject::from([(
                                        "path",
                                        JsonValue::from(packs_rel.as_str()),
                                    )]),
                                )
                            })?;
                        dropped.push(hash.to_string());
                    }
                }
                packs.push(PendingPack {
                    name: name.to_string(),
                    dropped,
                });
            }
        }
        pending.push(PendingRun {
            run: run.to_string(),
            decisions,
            packs,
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

fn pack_transition_rel(run: &str, name: &str) -> String {
    format!("gc/{run}/removals/pack-{name}")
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
            "gc-run-reuse-{}-{}-{}",
            std::process::id(),
            {
                // The clock alone is not unique (a coarse Windows timer gives two
                // parallel tests the same reading); this counter is.
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            },
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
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
            packs: Vec::new(),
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
