//! Why an object this store once held is not on disk — the read-only port
//! of `sweep.mjs`'s `explainMissingObject` / `whyItIsGone`, plus the
//! quarantine look-aside `verify` asks FIRST (physical evidence about these
//! bytes before the receipts' record of a decision about them).
//!
//! Five states, never two: `retired` (the sweep's own progress receipt says
//! this run took it), `receipts-overflowed` (the run that took it has since
//! been pruned by receipt retention; `gc/receipt-overflow.jsonl` — written
//! BEFORE the run directory was removed — still says it took it), `planned`
//! (a run DECIDED it collectable and never recorded taking it),
//! `unexplained` (no receipt accounts for it — an alarm),
//! `receipts-unreadable` (the receipts could not be READ). Sentences are
//! ported verbatim from `whyItIsGone`, the overflow one is new.
//!
//! All filesystem access goes through [`StoreFs`], the crate's one
//! `checkpoint_fs::RootedDir` shim. A receipt file obeys the append-only
//! tear law the journal scan lives by (CL-2/V8): a torn FINAL line is a
//! crash artifact and is tolerated — the rows before it are still evidence —
//! while a torn line ANYWHERE ELSE refuses `receipts/torn-interior`. A crash
//! can only tear the last line of an append-only file, so an interior tear
//! means the file was rewritten and no row in it is the sweep's word; verify
//! then reads the run as `receipts-unreadable`, which the owner-ruled R-6
//! doctrine classifies CANNOT-TELL (an I/O condition is not a corruption
//! verdict) rather than trusting rewritten evidence.

use std::path::{Path, PathBuf};

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, EntryMeta, PlatformRootedDir, RootedDir};

/// The sweep's run layout (`sweep.mjs`): `gc/<run>/decisions.jsonl` +
/// `gc/<run>/swept.jsonl`.
const GC_RUNS_DIR: &str = "gc";
const DECISIONS: &str = "decisions.jsonl";
const PROGRESS: &str = "swept.jsonl";
/// Append-only ledger of runs whose directories receipt retention pruned.
const OVERFLOW_LEDGER: &str = "gc/receipt-overflow.jsonl";

/// Receipt files are read unbounded in the JS (`readFile`); the RootedDir
/// law requires an explicit budget, so this role gets a generous one. A
/// receipt file past 64 MiB is not a receipt file any engine wrote.
const RECEIPT_BUDGET: ByteBudget = ByteBudget {
    role: "gc-receipt",
    bytes: 64 * 1024 * 1024,
};

/// The crate's one filesystem authority: a `RootedDir` over the store root,
/// plus the open-time error when acquisition failed, so every later fs site
/// can reproduce the JS behavior at THAT site — an absent store tree reads
/// as absent everywhere (JS: ENOENT is an answer at each readdir/readFile),
/// while any other acquisition failure is the error every site would have
/// raised.
pub struct StoreFs {
    rooted: Option<PlatformRootedDir>,
    open_error: Option<CheckpointError>,
}

impl StoreFs {
    /// Acquire the store root handle (the one ambient path resolution, per
    /// FS-THREAT-MODEL §4). Acquisition failure is recorded, not thrown:
    /// which SITES it degrades is each caller's JS-paired decision.
    pub fn open(root: &Path) -> Self {
        match RootedDir::open(root) {
            Ok(rooted) => StoreFs {
                rooted: Some(rooted),
                open_error: None,
            },
            Err(error) => StoreFs {
                rooted: None,
                open_error: Some(error),
            },
        }
    }

    /// `readdir(rel, {withFileTypes: true})`: `Ok(None)` = ENOENT.
    pub fn read_dir(&self, rel: &str) -> Result<Option<Vec<DirEntryInfo>>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.read_dir(rel),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// `readFile(rel)` (bounded by role): `Ok(None)` = ENOENT.
    pub fn read_file(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.read_file_bounded(rel, budget),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// `lstat(rel)`: `Ok(None)` = ENOENT.
    pub fn metadata(&self, rel: &str) -> Result<Option<EntryMeta>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.metadata(rel),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// Stream-hash the regular file at `rel` (sha256 hex + byte count).
    /// `Ok(None)` = ENOENT (including a mid-walk vanish).
    pub fn hash_file(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<(u64, String)>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => Ok(rooted
                .hash_file_streaming(rel, budget)?
                .map(|(outcome, hex)| (outcome.bytes, hex))),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }
}

/// `gone.state` values (`GONE_*` in sweep.mjs).
pub const GONE_RETIRED: &str = "retired";
pub const GONE_OVERFLOWED: &str = "receipts-overflowed";
pub const GONE_PLANNED: &str = "planned";
pub const GONE_UNEXPLAINED: &str = "unexplained";
pub const GONE_UNREADABLE: &str = "receipts-unreadable";

/// The receipt answer: which of the four states accounts for an absence.
#[derive(Debug)]
pub struct GoneExplanation {
    pub state: &'static str,
    pub run: Option<String>,
    pub at: JsonValue,
    pub reason: JsonValue,
    pub detail: Option<String>,
}

impl GoneExplanation {
    fn simple(state: &'static str) -> Self {
        GoneExplanation {
            state,
            run: None,
            at: JsonValue::Null,
            reason: JsonValue::Null,
            detail: None,
        }
    }
}

/// `quarantineCopy(dir, hash)` — the quarantined copy of an object, if this
/// store has one. ANY failure reading the quarantine directory is `None`
/// (the JS swallows it deliberately: the verdict is damaged either way, the
/// lookup only makes the sentence specific). Returns the full path for the
/// detail sentence.
pub fn quarantine_copy(fs: &StoreFs, store_root: &Path, hash: &str) -> Option<PathBuf> {
    let entries = fs.read_dir("quarantine").ok()??;
    let prefix = format!("{hash}.");
    let found = entries
        .iter()
        .map(|entry| entry.name.to_string_lossy().into_owned())
        .find(|name| name.starts_with(&prefix))?;
    Some(store_root.join("quarantine").join(found))
}

/// One receipt file as rows. An absent file is no rows; unreadable
/// propagates. The tear law mirrors `JournalScan`: a torn FINAL line is
/// tolerated (a crash artifact — the rows before it are still evidence), a
/// torn INTERIOR line refuses `receipts/torn-interior`. The tolerated tail
/// is dropped from the row stream silently: `GoneExplanation` has no
/// torn-channel and growing one would change verdict JSON — the law's teeth
/// are the interior refusal.
fn read_rows(fs: &StoreFs, rel: &str) -> Result<Vec<JsonValue>, CheckpointError> {
    let Some(bytes) = fs.read_file(rel, RECEIPT_BUDGET)? else {
        return Ok(Vec::new());
    };
    // Node's readFile(path, "utf8") lossy-decodes; the rows that survive are
    // still evidence, exactly as a torn last line is.
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .collect();
    let mut rows = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        match checkpoint_format::parse_plain_json(line) {
            Ok(row) => rows.push(row),
            Err(parse_error) => {
                if index == lines.len() - 1 {
                    break;
                }
                return Err(checkpoint_format::error::refusal(
                    "receipts/torn-interior",
                    format!(
                        "receipt file at {rel} has an unparseable line at position {} of {}; a crash can only tear the LAST line, so this file was rewritten",
                        index + 1,
                        lines.len()
                    ),
                    JsonObject::from([
                        ("file", JsonValue::from(rel)),
                        ("line_number", JsonValue::Int(index as i64 + 1)),
                        ("total_lines", JsonValue::Int(lines.len() as i64)),
                        ("cause", JsonValue::from(parse_error.message)),
                    ]),
                ));
            }
        }
    }
    Ok(rows)
}

/// `explainMissingObject({paths, kind, id})` — read the answer off the
/// receipts the sweep wrote BEFORE it unlinked anything.
pub fn explain_missing_object(
    fs: &StoreFs,
    store_root: &Path,
    kind: &str,
    id: &str,
) -> GoneExplanation {
    let gc_abs = store_root.join(GC_RUNS_DIR);
    let entries = match fs.read_dir(GC_RUNS_DIR) {
        // No gc/ directory means no sweep ever ran here — a real answer.
        Ok(None) => return GoneExplanation::simple(GONE_UNEXPLAINED),
        Ok(Some(entries)) => entries,
        Err(error) => {
            return GoneExplanation {
                state: GONE_UNREADABLE,
                detail: Some(format!("{} reading {}", error.code, gc_abs.display())),
                ..GoneExplanation::simple(GONE_UNREADABLE)
            };
        }
    };

    let matches = |row: &JsonValue| -> bool {
        row.as_object().is_some_and(|object| {
            object.get("kind") == Some(&JsonValue::from(kind))
                && object.get("id") == Some(&JsonValue::from(id))
        })
    };

    let mut decision: Option<GoneExplanation> = None;
    for entry in &entries {
        if entry.kind != EntryKind::Dir {
            continue;
        }
        let run = entry.name.to_string_lossy().into_owned();
        let run_rel = |file: &str| -> String {
            let mut rel = String::with_capacity(GC_RUNS_DIR.len() + 1 + run.len() + 1 + file.len());
            rel.push_str(GC_RUNS_DIR);
            rel.push('/');
            rel.push_str(&run);
            rel.push('/');
            rel.push_str(file);
            rel
        };
        let mut check = || -> Result<Option<GoneExplanation>, CheckpointError> {
            // THE PROGRESS ROW IS THE AUTHORITY ON WHAT WAS ACTUALLY TAKEN.
            for row in read_rows(fs, &run_rel(PROGRESS))? {
                if !(matches(&row)
                    && row.as_object().and_then(|o| o.get("present"))
                        == Some(&JsonValue::Bool(true)))
                {
                    continue;
                }
                let why = read_rows(fs, &run_rel(DECISIONS))?
                    .into_iter()
                    .find(|d| matches(d));
                return Ok(Some(GoneExplanation {
                    state: GONE_RETIRED,
                    run: Some(run.clone()),
                    at: row
                        .as_object()
                        .and_then(|o| o.get("at"))
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                    reason: why
                        .as_ref()
                        .and_then(|d| d.as_object())
                        .and_then(|o| o.get("reason"))
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                    detail: None,
                }));
            }
            // A DECISION WITHOUT A SWEPT ROW is remembered and kept looking.
            let planned = read_rows(fs, &run_rel(DECISIONS))?.into_iter().find(|d| {
                matches(d)
                    && d.as_object().and_then(|o| o.get("verdict"))
                        == Some(&JsonValue::from("collectable"))
            });
            if let Some(planned) = planned {
                if decision.is_none() {
                    decision = Some(GoneExplanation {
                        state: GONE_PLANNED,
                        run: Some(run.clone()),
                        at: JsonValue::Null,
                        reason: planned
                            .as_object()
                            .and_then(|o| o.get("reason"))
                            .cloned()
                            .unwrap_or(JsonValue::Null),
                        detail: None,
                    });
                }
            }
            Ok(None)
        };
        match check() {
            Ok(Some(retired)) => return retired,
            Ok(None) => {}
            Err(error) => {
                return GoneExplanation {
                    state: GONE_UNREADABLE,
                    run: Some(run.clone()),
                    at: JsonValue::Null,
                    reason: JsonValue::Null,
                    detail: Some(format!("{} reading the receipts of run {run}", error.code)),
                };
            }
        }
    }
    // A run directory that still exists is stronger evidence than the
    // ledger (it was returned above); the ledger outranks a bare `planned`
    // decision, because it records what the pruned run actually took.
    match overflow_row(fs, kind, id) {
        Ok(Some(overflowed)) => return overflowed,
        Ok(None) => {}
        Err(error) => {
            return GoneExplanation {
                state: GONE_UNREADABLE,
                detail: Some(format!(
                    "{} reading {}",
                    error.code,
                    store_root.join(OVERFLOW_LEDGER).display()
                )),
                ..GoneExplanation::simple(GONE_UNREADABLE)
            };
        }
    }
    decision.unwrap_or_else(|| GoneExplanation::simple(GONE_UNEXPLAINED))
}

/// The ledger row, if any, of a pruned run that took `kind`/`id`. An absent
/// ledger is no rows; an unreadable or interior-torn one is an error (the
/// caller turns it into the unreadable state — never a guess).
fn overflow_row(
    fs: &StoreFs,
    kind: &str,
    id: &str,
) -> Result<Option<GoneExplanation>, CheckpointError> {
    for row in read_rows(fs, OVERFLOW_LEDGER)? {
        let Some(object) = row.as_object() else {
            continue;
        };
        if object.get("record_type") != Some(&JsonValue::from("checkpoint-gc-receipt-overflow")) {
            continue;
        }
        let took_it = object
            .get("object_ids")
            .and_then(JsonValue::as_array)
            .is_some_and(|ids| {
                ids.iter().filter_map(JsonValue::as_object).any(|entry| {
                    entry.get("kind") == Some(&JsonValue::from(kind))
                        && entry.get("id") == Some(&JsonValue::from(id))
                })
            });
        if !took_it {
            continue;
        }
        return Ok(Some(GoneExplanation {
            state: GONE_OVERFLOWED,
            run: object
                .get("run")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            at: object
                .get("finished_at")
                .or_else(|| object.get("removed_at"))
                .cloned()
                .unwrap_or(JsonValue::Null),
            reason: object.get("reason").cloned().unwrap_or(JsonValue::Null),
            detail: None,
        }));
    }
    Ok(None)
}

/// `String(at).slice(0, 10)` — `at` is an ISO timestamp string in every
/// store the sweep wrote; take the first ten chars without splitting a
/// codepoint (a hostile non-ASCII `at` degrades the date hint, never the
/// verdict).
fn date_hint(at: &JsonValue) -> String {
    let text = crate::jsval::js_string(at);
    text.chars().take(10).collect()
}

/// `whyItIsGone(gone)` — one sentence per verdict, ported verbatim.
pub fn why_it_is_gone(gone: &GoneExplanation) -> String {
    match gone.state {
        GONE_RETIRED => {
            let on = if checkpoint_format::js_truthy(&gone.at) {
                format!(" on {}", date_hint(&gone.at))
            } else {
                String::new()
            };
            let reason = if checkpoint_format::js_truthy(&gone.reason) {
                format!(" ({})", crate::jsval::js_string(&gone.reason))
            } else {
                String::new()
            };
            format!(
                "Sweep run {}{} COLLECTED it{}: undo history that old has retired, which is retention working rather than damage — every checkpoint a head still names is kept forever.",
                gone.run.as_deref().unwrap_or("null"),
                on,
                reason
            )
        }
        GONE_OVERFLOWED => {
            let on = if checkpoint_format::js_truthy(&gone.at) {
                format!(" on {}", date_hint(&gone.at))
            } else {
                String::new()
            };
            format!(
                "Sweep run {}{} COLLECTED it, and that run's detailed receipts have since been pruned by receipt retention; the overflow ledger (gc/receipt-overflow.jsonl) still records it: undo history that old has retired, which is retention working rather than damage — every checkpoint a head still names is kept forever.",
                gone.run.as_deref().unwrap_or("null"),
                on
            )
        }
        GONE_PLANNED => {
            let reason = if checkpoint_format::js_truthy(&gone.reason) {
                format!(" ({})", crate::jsval::js_string(&gone.reason))
            } else {
                String::new()
            };
            format!(
                "Sweep run {} judged it collectable{} and never recorded taking it, so this store cannot say that run is what removed the bytes.",
                gone.run.as_deref().unwrap_or("null"),
                reason
            )
        }
        GONE_UNREADABLE => format!(
            "WHY IT IS GONE CANNOT BE DETERMINED here — this store's collection receipts could not be read ({}), so retention is not being claimed.",
            gone.detail.as_deref().unwrap_or("unreadable")
        ),
        _ => "NOTHING in this store's collection receipts accounts for it, so this was NOT retention doing its job — the bytes went missing some other way and that is worth looking into.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_match_the_js() {
        let unexplained = GoneExplanation::simple(GONE_UNEXPLAINED);
        assert_eq!(
            why_it_is_gone(&unexplained),
            "NOTHING in this store's collection receipts accounts for it, so this was NOT retention doing its job — the bytes went missing some other way and that is worth looking into."
        );
        let retired = GoneExplanation {
            state: GONE_RETIRED,
            run: Some("2026-01-30T00-00-00-000Z".to_string()),
            at: JsonValue::from("2026-01-30T00:00:00.000Z"),
            reason: JsonValue::from("beyond the 90-day horizon"),
            detail: None,
        };
        assert_eq!(
            why_it_is_gone(&retired),
            "Sweep run 2026-01-30T00-00-00-000Z on 2026-01-30 COLLECTED it (beyond the 90-day horizon): undo history that old has retired, which is retention working rather than damage — every checkpoint a head still names is kept forever."
        );
        let overflowed = GoneExplanation {
            state: GONE_OVERFLOWED,
            run: Some("r0".to_string()),
            at: JsonValue::from("2026-01-30T00:00:00.000Z"),
            reason: JsonValue::Null,
            detail: None,
        };
        assert!(why_it_is_gone(&overflowed).starts_with(
            "Sweep run r0 on 2026-01-30 COLLECTED it, and that run's detailed receipts"
        ));
        let planned = GoneExplanation {
            state: GONE_PLANNED,
            run: Some("r1".to_string()),
            at: JsonValue::Null,
            reason: JsonValue::Null,
            detail: None,
        };
        assert_eq!(
            why_it_is_gone(&planned),
            "Sweep run r1 judged it collectable and never recorded taking it, so this store cannot say that run is what removed the bytes."
        );
        let unreadable = GoneExplanation {
            state: GONE_UNREADABLE,
            run: None,
            at: JsonValue::Null,
            reason: JsonValue::Null,
            detail: Some("EACCES reading /store/gc".to_string()),
        };
        assert_eq!(
            why_it_is_gone(&unreadable),
            "WHY IT IS GONE CANNOT BE DETERMINED here — this store's collection receipts could not be read (EACCES reading /store/gc), so retention is not being claimed."
        );
    }
}
