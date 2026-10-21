//! The report: one JSON document answering, independently, what the store
//! on disk holds, what of it is authentic, what the heads point at, what is
//! reachable from the roots, and what a safe reconstruction contains.
//!
//! Rendering uses `checkpoint_format::stringify_json` — insertion-order
//! `JSON.stringify`-style output, the serializer for non-authoritative JSON.
//! No report byte is ever hashed, so
//! canonicalization is not required here.

use std::path::Path;

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::RootedDir;

use checkpoint_fs::budget::BudgetPolicy;

use crate::reach::{collect_roots, reachable_objects, Reachability, OBJECT_BLOB, OBJECT_RECORD};
use crate::reconstruct::{plan_reconstruction_with, ReconstructionPlan};
use crate::scan::{scan_store_with, StoreScan};
use crate::verdict::{State, Verdict};

/// Everything the tool knows about a store, before JSON rendering.
#[derive(Debug)]
pub struct RecoveryReport {
    pub store_path: String,
    pub scan: StoreScan,
    pub reachability: Reachability,
    pub roots_failure: Option<crate::reach::CannotTell>,
    /// Authentic objects (records + blobs) NOT reachable from any root.
    pub orphan_records: Vec<String>,
    pub orphan_blobs: Vec<String>,
    pub verdict: Verdict,
    pub reconstruction: ReconstructionPlan,
    pub receipt: Option<crate::reconstruct::ReconstructionReceipt>,
}

/// Scan and assess the store at `root` (already opened under containment).
/// Calibrated default budgets; the operator override path is
/// [`assess_with`].
pub fn assess<D: DirHandle>(root: &RootedDir<D>, store_path: &Path) -> RecoveryReport {
    assess_with(root, store_path, &BudgetPolicy::new())
}

/// [`assess`] under an explicit operator budget policy: scan,
/// reachability walk and reconstruction plan all read under the SAME
/// policy, so a member admitted by the operator is consistent end to end.
pub fn assess_with<D: DirHandle>(
    root: &RootedDir<D>,
    store_path: &Path,
    policy: &BudgetPolicy,
) -> RecoveryReport {
    let scan = scan_store_with(root, policy);

    // Roots first: a root set that cannot be enumerated makes the walk
    // cannot-tell regardless of what the walk itself could read.
    let (roots, roots_failure) = collect_roots(&scan);
    let mut reachability = reachable_objects(&scan, root, &roots, policy);
    if let Some(failure) = &roots_failure {
        reachability.complete = false;
        reachability.roots_complete = false;
        if reachability.reason.is_none() {
            reachability.reason = Some(failure.reason.clone());
            reachability.reason_detail = Some(failure.detail.clone());
        }
        reachability.reasons.insert(
            0,
            crate::reach::CannotTell {
                reason: failure.reason.clone(),
                detail: failure.detail.clone(),
            },
        );
    }

    // Orphans: authentic objects no root reaches. Informational — the
    // engine's verify reports orphans the same way (bytes on disk that
    // nothing names). Never damage: GC, not recovery, adjudicates them.
    let mut orphan_records = Vec::new();
    let mut orphan_blobs = Vec::new();
    for record in &scan.records {
        if record.state == State::Authentic {
            let id = record.verified_id.as_ref().expect("authentic");
            if !reachability
                .objects
                .contains_key(&format!("{OBJECT_RECORD}:{id}"))
            {
                orphan_records.push(id.clone());
            }
        }
    }
    for blob in &scan.blobs {
        if blob.state == State::Authentic {
            let address = blob
                .filed_hash
                .clone()
                .or_else(|| blob.actual_hash.clone())
                .expect("authentic blob");
            if !reachability
                .objects
                .contains_key(&format!("{OBJECT_BLOB}:{address}"))
            {
                orphan_blobs.push(address);
            }
        }
    }

    // The store verdict: worst of every member state, plus the reachability
    // facts that are statements about MISSING bytes. Ordering follows
    // Verdict order: damaged before cannot-tell.
    let mut verdict = Verdict::Intact;
    verdict.fold(&scan.config);
    verdict.fold(&scan.current_head);
    verdict.fold(&scan.heads_dir.state);
    verdict.fold(&scan.records_dir.state);
    verdict.fold(&scan.objects_dir.state);
    verdict.fold(&scan.journal.state);
    verdict.fold(&scan.restore_intent);
    verdict.fold(&scan.unknown_members_state);
    for head in &scan.heads {
        verdict.fold(&head.state);
    }
    for record in &scan.records {
        verdict.fold(&record.state);
    }
    for blob in &scan.blobs {
        verdict.fold(&blob.state);
    }
    for reason in &reachability.reasons {
        // A referenced object that is GONE is damage (`STORE-FORMAT.md`
        // §7.2 D1: "a missing object whose loss no receipt explains is
        // DAMAGED"). Recovery does not read GC receipts, so it never claims
        // `retired` — it says damaged and names the quarantine evidence, if
        // any, in the report. Everything else the walk could not answer is
        // cannot-tell.
        let missing_code = reason
            .detail
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let is_missing = matches!(
            reason.reason.as_str(),
            "object-unreadable" | "record-pruned-or-absent"
        ) && (reason.reason == "record-pruned-or-absent"
            || missing_code == "ENOENT");
        if is_missing {
            verdict.fold(&State::Damaged {
                code: reason.reason.clone(),
                detail: String::new(),
            });
        } else {
            verdict.fold(&State::Unreadable {
                code: reason.reason.clone(),
                detail: String::new(),
            });
        }
    }

    let reconstruction = plan_reconstruction_with(&scan, policy);

    RecoveryReport {
        store_path: store_path.display().to_string(),
        scan,
        reachability,
        roots_failure,
        orphan_records,
        orphan_blobs,
        verdict,
        reconstruction,
        receipt: None,
    }
}

fn state_json(state: &State) -> JsonValue {
    state.to_json()
}

fn states_row(state: &State) -> JsonObject {
    let mut row = JsonObject::new();
    row.set("state", JsonValue::from(state.label()));
    if let State::Damaged { code, .. } | State::Unreadable { code, .. } = state {
        row.set("code", JsonValue::from(code.clone()));
    }
    if let State::Damaged { detail, .. } | State::Unreadable { detail, .. } = state {
        row.set("detail", JsonValue::from(detail.clone()));
    }
    row
}

/// The process exit law: an INCOMPLETE reconstruction receipt exits 1
/// whatever the scan verdict — completeness (every planned member published
/// and copy-time reverified) is a condition on success, not an annotation.
/// Otherwise the verdict decides: intact 0, damaged 1, cannot-tell 3.
pub fn exit_code(report: &RecoveryReport) -> u8 {
    if let Some(receipt) = &report.receipt {
        if !receipt.complete {
            return 1;
        }
    }
    match report.verdict {
        Verdict::Intact => 0,
        Verdict::Damaged => 1,
        Verdict::CannotTell => 3,
    }
}

/// Render the report as JSON text (plus a trailing newline).
pub fn render_json(report: &RecoveryReport) -> String {
    let scan = &report.scan;
    let mut doc = JsonObject::new();

    doc.set("tool", JsonValue::from("checkpoint-salvage"));
    doc.set("store", JsonValue::from(report.store_path.clone()));
    doc.set(
        "mode",
        JsonValue::from(if report.receipt.is_some() {
            "reconstruct"
        } else {
            "report"
        }),
    );

    // -- config ------------------------------------------------------------
    let mut config = states_row(&scan.config);
    if let Some(value) = &scan.config_value {
        if let Some(project) = value.project_id() {
            config.set("project_id", JsonValue::from(project));
        }
        if let Some(root_id) = value.root_id() {
            config.set("root_id", JsonValue::from(root_id));
        }
        if let Some(schema) = value.schema_version() {
            config.set("schema_version", JsonValue::from(schema));
        }
    }
    doc.set("config", JsonValue::Object(config));

    // -- current head ------------------------------------------------------
    let mut current = states_row(&scan.current_head);
    if let Some(name) = &scan.current_name {
        current.set("name", JsonValue::from(name.clone()));
        let dangling = !scan
            .heads
            .iter()
            .any(|h| h.head.as_ref().map(|d| d.name.as_str()) == Some(name.as_str()));
        current.set("dangling", JsonValue::from(dangling));
    }
    doc.set("current_head", JsonValue::Object(current));

    // -- heads -------------------------------------------------------------
    let mut heads_row = states_row(&scan.heads_dir.state);
    let heads: Vec<JsonValue> = scan
        .heads
        .iter()
        .map(|head| {
            let mut row = states_row(&head.state);
            row.set("file", JsonValue::from(head.file.clone()));
            if let Some(decoded) = &head.head {
                row.set("name", JsonValue::from(decoded.name.clone()));
                row.set(
                    "checkpoint_id",
                    JsonValue::from(decoded.checkpoint_id.clone()),
                );
                row.set("promoted", JsonValue::from(decoded.promoted));
                let target_state = match scan.authentic_records.get(&decoded.checkpoint_id) {
                    Some(_) => "authentic",
                    None => {
                        if scan
                            .records
                            .iter()
                            .any(|r| r.filed_id == decoded.checkpoint_id)
                        {
                            "damaged-or-unreadable"
                        } else {
                            "absent"
                        }
                    }
                };
                row.set("target", JsonValue::from(target_state));
            }
            if head.name_mismatch {
                row.set("name_mismatch", JsonValue::from(true));
            }
            row.set("bytes", JsonValue::from(head.bytes as i64));
            JsonValue::Object(row)
        })
        .collect();
    heads_row.set("list", JsonValue::Array(heads));
    doc.set("heads", JsonValue::Object(heads_row));

    // -- records -----------------------------------------------------------
    let mut records_row = states_row(&scan.records_dir.state);
    let records: Vec<JsonValue> = scan
        .records
        .iter()
        .map(|record| {
            let mut row = states_row(&record.state);
            row.set("filed_id", JsonValue::from(record.filed_id.clone()));
            if let Some(id) = &record.verified_id {
                row.set("id", JsonValue::from(id.clone()));
            }
            if let Some(value) = &record.record {
                if let Some(ts) = value.get("ts").and_then(JsonValue::as_str) {
                    row.set("ts", JsonValue::from(ts));
                }
                if let Some(lanes) = value.get("lanes").and_then(JsonValue::as_object) {
                    row.set(
                        "lanes",
                        JsonValue::Array(lanes.keys().map(JsonValue::from).collect()),
                    );
                }
                if let Some(parents) = value.get("parents").and_then(JsonValue::as_array) {
                    row.set("parents", JsonValue::Array(parents.to_vec()));
                }
                if let Some(serial) = value.get("short_serial").and_then(JsonValue::as_str) {
                    row.set("short_serial", JsonValue::from(serial));
                }
            }
            if record.misfiled {
                row.set("misfiled", JsonValue::from(true));
            }
            row.set("bytes", JsonValue::from(record.bytes as i64));
            JsonValue::Object(row)
        })
        .collect();
    records_row.set("list", JsonValue::Array(records));
    doc.set("records", JsonValue::Object(records_row));

    // -- blobs -------------------------------------------------------------
    let mut blobs_row = states_row(&scan.objects_dir.state);
    let blobs: Vec<JsonValue> = scan
        .blobs
        .iter()
        .map(|blob| {
            let mut row = states_row(&blob.state);
            if let Some(hash) = &blob.filed_hash {
                row.set("hash", JsonValue::from(hash.clone()));
            }
            if let Some(actual) = &blob.actual_hash {
                row.set("actual_hash", JsonValue::from(actual.clone()));
            }
            if blob.misplaced {
                row.set("misplaced", JsonValue::from(true));
                row.set("path", JsonValue::from(blob.rel_path.clone()));
            }
            row.set("bytes", JsonValue::from(blob.bytes as i64));
            JsonValue::Object(row)
        })
        .collect();
    blobs_row.set("list", JsonValue::Array(blobs));
    doc.set("blobs", JsonValue::Object(blobs_row));

    // -- journal -----------------------------------------------------------
    let mut journal = states_row(&scan.journal.state);
    journal.set("entries", JsonValue::from(scan.journal.intact_rows as i64));
    if scan.journal.rows_truncated {
        // Retention cap reached (journal-row-bytes): `entries` is the honest
        // TOTAL; the parsed rows held for rooting are a prefix of it.
        journal.set("rows_truncated", JsonValue::from(true));
    }
    journal.set("lines", JsonValue::from(scan.journal.total_lines as i64));
    journal.set("bytes", JsonValue::from(scan.journal.bytes as i64));
    if scan.journal.torn_tail.is_some() {
        journal.set("torn_tail_tolerated", JsonValue::from(true));
    }
    doc.set("journal", JsonValue::Object(journal));

    // -- restore intent / quarantine / unknown members ---------------------
    doc.set("restore_intent", state_json(&scan.restore_intent));
    let mut quarantine = states_row(&scan.quarantine);
    quarantine.set(
        "files",
        JsonValue::Array(
            scan.quarantine_files
                .iter()
                .map(|f| JsonValue::from(f.clone()))
                .collect(),
        ),
    );
    doc.set("quarantine", JsonValue::Object(quarantine));
    if !matches!(scan.unknown_members_state, State::Intact) {
        // The root could not be listed: the list below is not a complete
        // answer, so say so rather than present it as "none".
        doc.set(
            "unknown_members_check",
            JsonValue::Object(states_row(&scan.unknown_members_state)),
        );
    }
    doc.set(
        "unknown_members",
        JsonValue::Array(
            scan.unknown_members
                .iter()
                .map(|m| JsonValue::from(m.clone()))
                .collect(),
        ),
    );

    // -- reachability ------------------------------------------------------
    let mut reach = JsonObject::new();
    reach.set("complete", JsonValue::from(report.reachability.complete));
    if let Some(reason) = &report.reachability.reason {
        reach.set("reason", JsonValue::from(reason.clone()));
        if let Some(detail) = &report.reachability.reason_detail {
            reach.set("detail", JsonValue::Object(detail.clone()));
        }
    }
    let reasons: Vec<JsonValue> = report
        .reachability
        .reasons
        .iter()
        .map(|r| {
            JsonValue::Object(JsonObject::from([
                ("reason", JsonValue::from(r.reason.clone())),
                ("detail", JsonValue::Object(r.detail.clone())),
            ]))
        })
        .collect();
    reach.set("reasons", JsonValue::Array(reasons));
    if report.reachability.reasons_truncated {
        reach.set("reasons_truncated", JsonValue::from(true));
    }
    let roots: Vec<JsonValue> = report
        .reachability
        .roots
        .iter()
        .map(|r| {
            JsonValue::Object(JsonObject::from([
                ("kind", JsonValue::from(r.kind.clone())),
                ("name", JsonValue::from(r.name.clone())),
                ("checkpoint_id", JsonValue::from(r.checkpoint_id.clone())),
            ]))
        })
        .collect();
    reach.set("roots", JsonValue::Array(roots));
    reach.set(
        "roots_complete",
        JsonValue::from(report.reachability.roots_complete),
    );
    reach.set(
        "records",
        JsonValue::from(report.reachability.records as i64),
    );
    let objects: Vec<JsonValue> = report
        .reachability
        .objects
        .values()
        .map(|o| {
            JsonValue::Object(JsonObject::from([
                ("key", JsonValue::from(format!("{}:{}", o.kind, o.id))),
                ("kind", JsonValue::from(o.kind.clone())),
                ("id", JsonValue::from(o.id.clone())),
                ("bytes", JsonValue::from(o.bytes as i64)),
                (
                    "roots",
                    JsonValue::Array(o.roots.iter().map(|r| JsonValue::from(r.clone())).collect()),
                ),
            ]))
        })
        .collect();
    reach.set("objects", JsonValue::Array(objects));
    doc.set("reachability", JsonValue::Object(reach));

    // -- orphans -----------------------------------------------------------
    doc.set(
        "orphans",
        JsonValue::Object(JsonObject::from([
            (
                "records",
                JsonValue::Array(
                    report
                        .orphan_records
                        .iter()
                        .map(|id| JsonValue::from(id.clone()))
                        .collect(),
                ),
            ),
            (
                "blobs",
                JsonValue::Array(
                    report
                        .orphan_blobs
                        .iter()
                        .map(|id| JsonValue::from(id.clone()))
                        .collect(),
                ),
            ),
        ])),
    );

    // -- verdict -----------------------------------------------------------
    doc.set("verdict", JsonValue::from(report.verdict.label()));

    // -- reconstruction ----------------------------------------------------
    let mut recon = JsonObject::new();
    let count = |kind: &str| {
        report
            .reconstruction
            .entries
            .iter()
            .filter(|e| e.kind == kind)
            .count() as i64
    };
    recon.set("records", JsonValue::from(count("record")));
    recon.set("blobs", JsonValue::from(count("blob")));
    recon.set("heads", JsonValue::from(count("head")));
    recon.set(
        "config",
        JsonValue::from(report.reconstruction.config_included),
    );
    recon.set(
        "current_head",
        JsonValue::from(report.reconstruction.current_head_included),
    );
    match &report.reconstruction.journal {
        crate::reconstruct::JournalPlan::Absent => {
            recon.set("journal", JsonValue::from("absent"));
        }
        crate::reconstruct::JournalPlan::IntactRows { .. } => {
            recon.set("journal", JsonValue::from("intact-rows"));
        }
        crate::reconstruct::JournalPlan::Excluded(reason) => {
            recon.set("journal", JsonValue::from(format!("excluded: {reason}")));
        }
    }
    let excluded: Vec<JsonValue> = report
        .reconstruction
        .excluded
        .iter()
        .map(|e| {
            JsonValue::Object(JsonObject::from([
                ("kind", JsonValue::from(e.kind)),
                ("id", JsonValue::from(e.id.clone())),
                ("reason", JsonValue::from(e.reason.clone())),
            ]))
        })
        .collect();
    recon.set("excluded", JsonValue::Array(excluded));
    recon.set(
        "verdict",
        JsonValue::from(if report.reconstruction.excluded.is_empty() {
            "complete"
        } else {
            "partial"
        }),
    );
    doc.set("reconstruction", JsonValue::Object(recon));

    // -- receipt (reconstruct mode) ---------------------------------------
    if let Some(receipt) = &report.receipt {
        let written: Vec<JsonValue> = receipt
            .written
            .iter()
            .map(|(path, bytes)| {
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(path.clone())),
                    ("bytes", JsonValue::from(*bytes as i64)),
                ]))
            })
            .collect();
        doc.set(
            "receipt",
            JsonValue::Object(JsonObject::from([
                ("written", JsonValue::Array(written)),
                (
                    "excluded_count",
                    JsonValue::from(receipt.excluded.len() as i64),
                ),
                (
                    "changed_since_scan",
                    JsonValue::Array(
                        receipt
                            .changed_since_scan
                            .iter()
                            .map(|p| JsonValue::from(p.clone()))
                            .collect(),
                    ),
                ),
                ("journal_rows", JsonValue::from(receipt.journal_rows as i64)),
                (
                    "journal_torn_tail_dropped",
                    JsonValue::from(receipt.journal_torn_tail_dropped),
                ),
                ("complete", JsonValue::from(receipt.complete)),
                (
                    "incomplete_reasons",
                    JsonValue::Array(
                        receipt
                            .incomplete_reasons
                            .iter()
                            .map(|r| JsonValue::from(r.clone()))
                            .collect(),
                    ),
                ),
            ])),
        );
    }

    let mut text = checkpoint_format::stringify_json(&JsonValue::Object(doc))
        .unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    text
}
