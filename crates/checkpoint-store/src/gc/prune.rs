//! GC receipt retention: bound `gc/<run>/` directories.
//!
//! Every consented GC run leaves a directory of receipts (decisions,
//! progress, done marker, staged removals). They are the evidence behind
//! `verify`'s "retention collected this, it is not damage" answer, and
//! they used to accumulate forever. After a run completes, the newest
//! [`RECEIPT_RUN_LIMIT`] FINISHED runs are kept whole; an older finished
//! run is first SUMMARIZED into one immutable row of the append-only
//! `gc/receipt-overflow.jsonl` ledger (which objects it took, and when),
//! and only then removed. The ledger row is what lets `explain_missing_object`
//! keep saying "GC took it legitimately" for an object whose own receipts
//! no longer exist.
//!
//! Never removed: a run without `done.json` (unfinished — its receipts are
//! the recovery input of the next run), a run whose receipts cannot be
//! read or summarized (we will not destroy evidence we could not copy), and
//! a run holding a `salvage-<pack>.json` receipt: recovery salvaged a pack
//! none of whose stranded copies was intact, and those damaged copies (which
//! may still hold most bytes of the objects it names unrecoverable) stay
//! until an operator removes the receipt (STORE-FORMAT §11.5). Such a run
//! is neither counted nor removed.
//! Removal is handle-relative through the store authority, entry by entry;
//! a plain recursive delete by pathname is exactly what this store's
//! deletion discipline forbids. `done.json` goes LAST so a crash mid-removal
//! leaves a run that still reads as finished and is simply pruned again.

use std::collections::BTreeSet;

use checkpoint_format::{iso_ms_utc, parse_plain_json, CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir};

use super::plan::resolve_entry_kind;
use super::receipts::{append_row, parse_swept_rows, valid_run, RECEIPT_BUDGET};

/// Finished runs kept whole.
pub(crate) const RECEIPT_RUN_LIMIT: usize = 8;

pub(crate) const OVERFLOW_LEDGER: &str = "gc/receipt-overflow.jsonl";

pub(crate) struct PruneSkip {
    pub run: String,
    pub reason: &'static str,
}

#[derive(Default)]
pub(crate) struct PruneOutcome {
    pub pruned: Vec<String>,
    pub skipped: Vec<PruneSkip>,
    pub kept: usize,
}

struct Finished {
    run: String,
    finished_at: String,
}

fn rows_of(
    authority: &PlatformRootedDir,
    rel: &str,
) -> Result<Option<Vec<JsonObject>>, CheckpointError> {
    let Some(bytes) = authority.read_file_bounded(rel, RECEIPT_BUDGET)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        checkpoint_format::error::refusal(
            "json/invalid-utf8",
            "input is not valid UTF-8",
            JsonObject::from([("path", JsonValue::from(rel))]),
        )
    })?;
    let mut rows = Vec::new();
    for raw in text.lines().filter(|line| !line.trim().is_empty()) {
        let parsed = parse_plain_json(raw)?;
        let Some(object) = parsed.into_object() else {
            return Err(checkpoint_format::error::refusal(
                "json/bad-shape",
                "a GC receipt row must be an object",
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        };
        rows.push(object);
    }
    Ok(Some(rows))
}

fn str_of<'a>(row: &'a JsonObject, key: &str) -> Option<&'a str> {
    row.get(key).and_then(JsonValue::as_str)
}

fn number_of(row: &JsonObject, key: &str) -> u64 {
    match row.get(key) {
        Some(JsonValue::Int(n)) if *n >= 0 => *n as u64,
        Some(JsonValue::ApiNumber(n)) if n.get() >= 0.0 => n.get() as u64,
        _ => 0,
    }
}

/// Runs that have a readable `done.json` with a `finished_at`, plus the
/// runs we must not touch and why.
fn survey(
    authority: &PlatformRootedDir,
    skipped: &mut Vec<PruneSkip>,
) -> Result<Vec<Finished>, CheckpointError> {
    let Some(mut entries) = authority.read_dir_bounded("gc", ByteBudget::DIR_ENTRIES)? else {
        return Ok(Vec::new());
    };
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let mut finished = Vec::new();
    for entry in entries {
        if !matches!(entry.kind, EntryKind::Dir | EntryKind::Unknown) {
            continue;
        }
        let Some(run) = entry.name.to_str().filter(|run| valid_run(run)) else {
            continue;
        };
        if entry.kind == EntryKind::Unknown {
            if format!("gc/{run}") == OVERFLOW_LEDGER {
                continue;
            }
            match authority.metadata(&format!("gc/{run}")) {
                Ok(Some(meta)) if meta.kind == EntryKind::Dir => {}
                Ok(Some(_)) | Ok(None) => continue,
                Err(_) => {
                    skipped.push(PruneSkip {
                        run: run.to_string(),
                        reason: "unreadable-receipts",
                    });
                    continue;
                }
            }
        }
        // No done marker: unfinished, never ours to remove (and not counted).
        let Some(bytes) =
            authority.read_file_bounded(&format!("gc/{run}/done.json"), RECEIPT_BUDGET)?
        else {
            continue;
        };
        // Salvage evidence: kept until an operator releases it (not counted).
        if holds_salvage_evidence(authority, run)? {
            skipped.push(PruneSkip {
                run: run.to_string(),
                reason: SALVAGE_EVIDENCE,
            });
            continue;
        }
        let done = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| parse_plain_json(text.trim()).ok())
            .and_then(JsonValue::into_object);
        let finished_at = done
            .as_ref()
            .filter(|done| str_of(done, "record_type") == Some("checkpoint-gc-run"))
            .and_then(|done| str_of(done, "finished_at"))
            .map(str::to_string);
        match finished_at {
            Some(finished_at) => finished.push(Finished {
                run: run.to_string(),
                finished_at,
            }),
            None => skipped.push(PruneSkip {
                run: run.to_string(),
                reason: "unreadable-done-marker",
            }),
        }
    }
    Ok(finished)
}

/// The skip reason for a run kept for its salvage evidence.
const SALVAGE_EVIDENCE: &str = "salvage-evidence";

/// Does `gc/<run>/` hold a `salvage-<pack>.json` receipt?
fn holds_salvage_evidence(
    authority: &PlatformRootedDir,
    run: &str,
) -> Result<bool, CheckpointError> {
    let Some(entries) =
        authority.read_dir_bounded(&format!("gc/{run}"), ByteBudget::DIR_ENTRIES)?
    else {
        return Ok(false);
    };
    Ok(entries.iter().any(|entry| {
        entry
            .name
            .to_str()
            .is_some_and(|name| name.starts_with("salvage-") && name.ends_with(".json"))
    }))
}

/// Everything the ledger records about one run, or a refusal to summarize.
struct Summary {
    swept_objects: u64,
    swept_bytes: u64,
    object_ids: Vec<(String, String)>,
    finished_at: String,
}

/// Objects a run took: its progress rows (`present: true`) united with its
/// `removals/` transition names. The union covers the crash window where an
/// object was unlinked but its progress row never written — the transition
/// name survives it.
fn summarize(
    authority: &PlatformRootedDir,
    run: &str,
    finished_at: &str,
) -> Result<Summary, CheckpointError> {
    let mut taken: BTreeSet<(String, String)> = BTreeSet::new();
    let mut bytes_by_id: std::collections::BTreeMap<(String, String), u64> = Default::default();
    if let Some(rows) = rows_of(authority, &format!("gc/{run}/decisions.jsonl"))? {
        for row in &rows {
            if let (Some(kind), Some(id)) = (str_of(row, "kind"), str_of(row, "id")) {
                bytes_by_id.insert((kind.to_string(), id.to_string()), number_of(row, "bytes"));
            }
        }
    }
    let swept_rel = format!("gc/{run}/swept.jsonl");
    if let Some(bytes) = authority.read_file_bounded(&swept_rel, RECEIPT_BUDGET)? {
        for row in &parse_swept_rows(&bytes, &swept_rel)?.rows {
            if row.get("present") != Some(&JsonValue::Bool(true)) {
                continue;
            }
            if let (Some(kind), Some(id)) = (str_of(row, "kind"), str_of(row, "id")) {
                let key = (kind.to_string(), id.to_string());
                bytes_by_id.insert(key.clone(), number_of(row, "bytes"));
                taken.insert(key);
            }
        }
    }
    if let Some(entries) =
        authority.read_dir_bounded(&format!("gc/{run}/removals"), ByteBudget::DIR_ENTRIES)?
    {
        for entry in entries {
            let Some(name) = entry.name.to_str() else {
                continue;
            };
            // `<kind>-<id>`; kinds are `record` and `blob`.
            if let Some((kind, id)) = name.split_once('-') {
                if matches!(kind, "record" | "blob") {
                    taken.insert((kind.to_string(), id.to_string()));
                }
            }
        }
    }
    let swept_bytes = taken
        .iter()
        .map(|key| bytes_by_id.get(key).copied().unwrap_or(0))
        .sum();
    Ok(Summary {
        swept_objects: taken.len() as u64,
        swept_bytes,
        object_ids: taken.into_iter().collect(),
        finished_at: finished_at.to_string(),
    })
}

fn ledger_row(run: &str, summary: &Summary, now: f64) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        (
            "record_type",
            JsonValue::from("checkpoint-gc-receipt-overflow"),
        ),
        ("run", JsonValue::from(run)),
        ("reason", JsonValue::from("receipt-retention-limit")),
        ("limit", JsonValue::Int(RECEIPT_RUN_LIMIT as i64)),
        ("finished_at", JsonValue::from(summary.finished_at.as_str())),
        (
            "swept_objects",
            JsonValue::Int(summary.swept_objects as i64),
        ),
        ("swept_bytes", JsonValue::Int(summary.swept_bytes as i64)),
        (
            "object_ids",
            JsonValue::Array(
                summary
                    .object_ids
                    .iter()
                    .map(|(kind, id)| {
                        JsonValue::Object(JsonObject::from([
                            ("kind", JsonValue::from(kind.as_str())),
                            ("id", JsonValue::from(id.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
        ("removed_at", JsonValue::from(iso_ms_utc(now as i64))),
    ]))
}

/// Preflight for removal: every entry of the run must be a plain file, or
/// one of the two known transition directories holding only plain files.
/// Anything else is a stranger this code will not delete around.
fn removal_plan(
    authority: &PlatformRootedDir,
    run: &str,
) -> Result<Option<Vec<String>>, CheckpointError> {
    let base = format!("gc/{run}");
    let Some(entries) = authority.read_dir_bounded(&base, ByteBudget::DIR_ENTRIES)? else {
        return Ok(Some(Vec::new()));
    };
    let mut files = Vec::new();
    for entry in entries {
        let Some(name) = entry.name.to_str() else {
            return Ok(None);
        };
        let rel = format!("{base}/{name}");
        let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
            continue;
        };
        match entry_kind {
            EntryKind::File => files.push(rel),
            EntryKind::Dir if matches!(name, "removals" | "head-removals") => {
                let Some(inner) = authority.read_dir_bounded(&rel, ByteBudget::DIR_ENTRIES)? else {
                    continue;
                };
                for item in inner {
                    let Some(item_name) = item.name.to_str() else {
                        return Ok(None);
                    };
                    let item_rel = format!("{rel}/{item_name}");
                    let Some(item_kind) = resolve_entry_kind(authority, &item_rel, item.kind)?
                    else {
                        continue;
                    };
                    if item_kind != EntryKind::File {
                        return Ok(None);
                    }
                    files.push(item_rel);
                }
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(files))
}

/// Remove a planned run directory handle-relative, `done.json` last.
fn remove_run(
    authority: &PlatformRootedDir,
    run: &str,
    files: Vec<String>,
) -> Result<(), CheckpointError> {
    let base = format!("gc/{run}");
    let done = format!("{base}/done.json");
    for rel in files.iter().filter(|rel| **rel != done) {
        authority.revalidate_binding()?;
        authority.remove_entry(rel)?;
    }
    for sub in ["removals", "head-removals"] {
        let rel = format!("{base}/{sub}");
        if authority.metadata(&rel)?.is_some() {
            authority.remove_empty_dir(&rel)?;
        }
    }
    authority.revalidate_binding()?;
    // Keep the completion marker until the removal of its recovery inputs
    // is durable. A retry must never recover a sweep from partially pruned receipts.
    #[cfg(unix)]
    authority.sync_directory(&base)?;
    authority.remove_entry(&done)?;
    authority.remove_empty_dir(&base)?;
    #[cfg(unix)]
    authority.sync_directory("gc")?;
    Ok(())
}

/// Keep the newest [`RECEIPT_RUN_LIMIT`] finished runs, ledger-then-remove
/// the rest (oldest first). Per-run trouble becomes a recorded skip so a
/// completed sweep is never reported as failed over housekeeping.
pub(crate) fn prune(
    authority: &PlatformRootedDir,
    now: f64,
) -> Result<PruneOutcome, CheckpointError> {
    authority.revalidate_binding()?;
    let mut outcome = PruneOutcome::default();
    let mut finished = survey(authority, &mut outcome.skipped)?;
    // Newest first: finished_at, then run id (ids embed a timestamp).
    finished.sort_by(|a, b| {
        b.finished_at
            .cmp(&a.finished_at)
            .then_with(|| b.run.cmp(&a.run))
    });
    outcome.kept = finished.len().min(RECEIPT_RUN_LIMIT);
    if finished.len() <= RECEIPT_RUN_LIMIT {
        return Ok(outcome);
    }
    let ledgered: BTreeSet<String> = rows_of(authority, OVERFLOW_LEDGER)?
        .unwrap_or_default()
        .iter()
        .filter_map(|row| str_of(row, "run").map(str::to_string))
        .collect();
    // Oldest first, so a crash leaves the newest overflow runs intact.
    for old in finished.iter().skip(RECEIPT_RUN_LIMIT).rev() {
        let run = old.run.as_str();
        let summary = match summarize(authority, run, &old.finished_at) {
            Ok(summary) => summary,
            Err(_) => {
                outcome.skipped.push(PruneSkip {
                    run: run.to_string(),
                    reason: "unreadable-receipts",
                });
                continue;
            }
        };
        let files = match removal_plan(authority, run) {
            Ok(Some(files)) => files,
            Ok(None) => {
                outcome.skipped.push(PruneSkip {
                    run: run.to_string(),
                    reason: "unexpected-entry",
                });
                continue;
            }
            Err(_) => {
                outcome.skipped.push(PruneSkip {
                    run: run.to_string(),
                    reason: "unreadable-receipts",
                });
                continue;
            }
        };
        // THE LEDGER ROW IS DURABLE BEFORE THE FIRST UNLINK. A row already
        // there (a crash after it, before removal finished) is not repeated:
        // the ledger is append-only and one row per run.
        if !ledgered.contains(run) {
            if let Err(error) =
                append_row(authority, OVERFLOW_LEDGER, ledger_row(run, &summary, now))
            {
                if error.code == "fs/budget-exceeded" {
                    outcome.skipped.push(PruneSkip {
                        run: run.to_string(),
                        reason: "overflow-budget",
                    });
                    continue;
                }
                return Err(error);
            }
        }
        crate::seam::crash_point("gc:overflow-row-written-run-unremoved");
        remove_run(authority, run, files)?;
        outcome.pruned.push(run.to_string());
    }
    Ok(outcome)
}

pub(crate) fn payload(outcome: &PruneOutcome) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("limit", JsonValue::Int(RECEIPT_RUN_LIMIT as i64)),
        ("kept", JsonValue::Int(outcome.kept as i64)),
        (
            "pruned",
            JsonValue::Array(
                outcome
                    .pruned
                    .iter()
                    .map(|run| JsonValue::from(run.as_str()))
                    .collect(),
            ),
        ),
        (
            "skipped",
            JsonValue::Array(
                outcome
                    .skipped
                    .iter()
                    .map(|skip| {
                        JsonValue::Object(JsonObject::from([
                            ("run", JsonValue::from(skip.run.as_str())),
                            ("reason", JsonValue::from(skip.reason)),
                        ]))
                    })
                    .collect(),
            ),
        ),
        ("ledger", JsonValue::from(OVERFLOW_LEDGER)),
    ]))
}

pub(crate) fn lines(outcome: &PruneOutcome) -> Vec<String> {
    let mut lines = Vec::new();
    if !outcome.pruned.is_empty() {
        lines.push(format!(
            "Pruned {} old GC receipt run(s), keeping the newest {}; each is summarized in {}.",
            outcome.pruned.len(),
            RECEIPT_RUN_LIMIT,
            OVERFLOW_LEDGER
        ));
    }
    for skip in &outcome.skipped {
        if skip.reason == SALVAGE_EVIDENCE {
            lines.push(format!(
                "-- kept GC receipt run {}: it holds the damaged copies of a salvaged pack (gc/{}/salvage-*.json names what could not be recovered); remove that receipt by hand to release the run (docs/STORE-FORMAT.md §11.5).",
                skip.run, skip.run
            ));
            continue;
        }
        lines.push(format!(
            "-- kept GC receipt run {} ({}): receipts are never removed unless they could be summarized first.",
            skip.run, skip.reason
        ));
    }
    lines
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use checkpoint_fs::directory_sync_test::observe;

    #[test]
    fn pruning_syncs_child_removals_before_unsealing_a_run() {
        let root = std::env::temp_dir().join(format!("gc-prune-sync-{}", std::process::id()));
        let root = checkpoint_testdir::TestDir::adopt(root);
        let run = root.join("gc").join("finished");
        let removals = run.join("removals");
        std::fs::create_dir_all(&removals).unwrap();
        std::fs::write(removals.join("blob"), b"").unwrap();
        std::fs::write(run.join("done.json"), b"{}").unwrap();
        let authority = PlatformRootedDir::open(&root).unwrap();
        let run_id = PlatformRootedDir::open(&run).unwrap().identity();
        let hook = observe(move |dir| {
            if dir == run_id {
                return Err(std::io::Error::from_raw_os_error(5));
            }
            Ok(())
        });

        let result = remove_run(
            &authority,
            "finished",
            vec!["gc/finished/removals/blob".to_string()],
        );
        assert_eq!(result.unwrap_err().code, "EIO");
        assert!(!removals.exists());
        assert!(run.join("done.json").is_file());

        drop(hook);
        let gc_id = PlatformRootedDir::open(&root.join("gc"))
            .unwrap()
            .identity();
        let synced = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = synced.clone();
        let removed_run = run.clone();
        let hook = observe(move |dir| {
            if dir == gc_id {
                assert!(!removed_run.exists());
                seen.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(())
        });
        remove_run(&authority, "finished", Vec::new()).unwrap();
        assert!(!run.exists());
        drop(hook);
        assert!(synced.load(std::sync::atomic::Ordering::Relaxed));
    }
}
