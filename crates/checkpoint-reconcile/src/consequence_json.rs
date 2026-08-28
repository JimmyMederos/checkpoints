//! THE ONE announcement/assessment serialization (Wave-3 re-review P1).
//!
//! Frozen JS machine contract: files-restore.mjs `describeDeleteSet`
//! (:427-446), `describeWriteSet` (:531-542), and the assessment's
//! never_captured null-vs-array law. BOTH consumers — the consent
//! consequence receipt (execute.rs) and the ceremony refusal payloads —
//! serialize through THESE functions, so a second projection cannot
//! drift. Fallible by the numeric law: any measured value outside the
//! JS safe-integer range refuses `restore/consequence-out-of-range`.

use crate::announce::{Announcement, Assessment, RefusalKind};
use checkpoint_format::{error, JsonObject, JsonValue};

/// JS Number.MAX_SAFE_INTEGER — the canonical safe-integer ceiling.
const SAFE_INT_MAX: u64 = (1u64 << 53) - 1;

fn int(v: u64) -> Result<JsonValue, CheckpointError> {
    if v > SAFE_INT_MAX {
        return Err(error::refusal(
            "restore/consequence-out-of-range",
            format!("measured value {v} exceeds the safe integer range"),
            JsonObject::new(),
        ));
    }
    Ok(JsonValue::Int(v as i64))
}

fn usize_int(v: usize) -> Result<JsonValue, CheckpointError> {
    int(v as u64)
}

/// CANONICAL CheckpointError projection: code + message + canonical
/// detail bytes — two errors differing only in message/detail never
/// collapse into one another.
pub fn error_json(e: &CheckpointError) -> Result<JsonValue, CheckpointError> {
    let detail_canonical =
        checkpoint_format::canonical_bytes(&JsonValue::Object(e.detail.clone()))?;
    let detail = String::from_utf8(detail_canonical).map_err(|_| {
        error::refusal(
            "restore/detail-not-utf8",
            "error detail bytes are not UTF-8",
            JsonObject::new(),
        )
    })?;
    Ok(JsonValue::Object(JsonObject::from([
        ("code", JsonValue::from(e.code)),
        ("message", JsonValue::from(e.message.as_str())),
        ("detail", JsonValue::from(detail)),
    ])))
}

fn strs(items: &[String]) -> JsonValue {
    JsonValue::Array(items.iter().map(|s| JsonValue::from(s.as_str())).collect())
}

/// The delete-half + write-half machine object, field-complete against
/// the frozen oracle (`count`/`total_bytes`/`targets`/`top_paths`, the
/// write half's counts and top rows) plus the Rust strengthenings
/// (cannot_tell_deletes with FULL error objects; declared in
/// GATE4-WAVE3-PLAN.md). Every `targets[].resolved` carries the
/// handle-observed landing place `resolveForUnlink` measured — the
/// frozen files-restore.mjs:416 field, populated by describe_delete_set.
pub fn announcement_json(a: &Announcement) -> Result<JsonValue, CheckpointError> {
    // Delete half.
    let count = usize_int(a.deletes.len())?;
    let mut total_bytes: u64 = 0;
    let mut targets = Vec::with_capacity(a.deletes.len());
    for d in &a.deletes {
        total_bytes = total_bytes.saturating_add(d.size);
        targets.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(d.path.as_str())),
            // THE FROZEN FIELD (files-restore.mjs:416): the
            // handle-observed landing place resolveForUnlink measured.
            (
                "resolved",
                JsonValue::from(d.resolved.display().to_string()),
            ),
            ("size", int(d.size)?),
            ("is_link", JsonValue::Bool(d.is_link)),
        ])));
    }
    let mut ranked: Vec<&crate::announce::DeleteRow> = a.deletes.iter().collect();
    ranked.sort_by(|x, y| y.size.cmp(&x.size).then(x.path.cmp(&y.path)));
    let mut top_paths = Vec::new();
    for d in ranked.into_iter().take(10) {
        top_paths.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(d.path.as_str())),
            ("size", int(d.size)?),
            ("is_link", JsonValue::Bool(d.is_link)),
        ])));
    }

    // Write half.
    let overwrite_count = usize_int(a.overwrites.len())?;
    let mut overwrite_bytes_total: u64 = 0;
    let mut overwrite_paths = Vec::with_capacity(a.overwrites.len());
    for o in &a.overwrites {
        overwrite_bytes_total = overwrite_bytes_total.saturating_add(o.bytes_at_risk);
        overwrite_paths.push(JsonValue::from(o.path.as_str()));
    }
    let mut oranked: Vec<&crate::announce::OverwriteRow> = a.overwrites.iter().collect();
    oranked.sort_by(|x, y| {
        y.bytes_at_risk
            .cmp(&x.bytes_at_risk)
            .then(x.path.cmp(&y.path))
    });
    let mut overwrite_top_paths = Vec::new();
    for o in oranked.into_iter().take(10) {
        overwrite_top_paths.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(o.path.as_str())),
            ("bytes_at_risk", int(o.bytes_at_risk)?),
            ("is_link", JsonValue::Bool(o.is_link)),
            (
                "new_size",
                match o.new_size {
                    Some(n) => int(n)?,
                    None => JsonValue::Null,
                },
            ),
        ])));
    }
    let create_count = usize_int(a.creates.len())?;
    let relink_count = usize_int(a.relinks.len())?;
    let verified_count = usize_int(a.verified_count)?;

    // Typed non-ok rows — errors preserved WHOLE (code+message+detail).
    let mut gone = Vec::new();
    for p in &a.gone_deletes {
        gone.push(JsonValue::from(p.as_str()));
    }
    let mut escaped = Vec::new();
    for (p, r) in &a.escaped_deletes {
        escaped.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(p.as_str())),
            ("resolved", JsonValue::from(r.display().to_string())),
        ])));
    }
    let mut boundary_escaped = Vec::new();
    for (p, b, r) in &a.boundary_escaped_deletes {
        boundary_escaped.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(p.as_str())),
            ("boundary", JsonValue::from(b.as_str())),
            ("resolved", JsonValue::from(r.display().to_string())),
        ])));
    }
    let mut cannot_tell = Vec::new();
    for (p, e) in &a.cannot_tell_deletes {
        cannot_tell.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(p.as_str())),
            ("error", error_json(e)?),
        ])));
    }
    let mut blocked = Vec::new();
    for b in &a.blocked_writes {
        blocked.push(JsonValue::Object(JsonObject::from([
            ("path", JsonValue::from(b.path.as_str())),
            (
                "resolved",
                JsonValue::from(b.resolved.display().to_string()),
            ),
        ])));
    }
    let mut write_refused = Vec::new();
    for r in &a.write_refused {
        let state = match &r.kind {
            RefusalKind::OutsideRoot(resolved) => JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(r.path.as_str())),
                ("state", JsonValue::from("outside")),
                ("resolved", JsonValue::from(resolved.display().to_string())),
            ])),
            RefusalKind::Boundary { boundary, resolved } => JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(r.path.as_str())),
                ("state", JsonValue::from("protected")),
                ("boundary", JsonValue::from(boundary.as_str())),
                ("resolved", JsonValue::from(resolved.display().to_string())),
            ])),
            RefusalKind::ContentUnmeasurableButWritable(e) => {
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(r.path.as_str())),
                    ("state", JsonValue::from("unmeasurable")),
                    ("error", error_json(e)?),
                ]))
            }
            RefusalKind::StructuralRefusal(e) => JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(r.path.as_str())),
                ("state", JsonValue::from("structural")),
                ("error", error_json(e)?),
            ])),
        };
        write_refused.push(state);
    }

    Ok(JsonValue::Object(JsonObject::from([
        // DECLARED EXTENSION over the frozen delete-half object: the Rust
        // renderer names the tree the measurement was made against.
        ("root", JsonValue::from(a.root.as_str())),
        ("count", count),
        ("total_bytes", int(total_bytes)?),
        ("targets", JsonValue::Array(targets)),
        ("top_paths", JsonValue::Array(top_paths)),
        ("overwrite_count", overwrite_count),
        ("overwrite_bytes", int(overwrite_bytes_total)?),
        ("overwrite", JsonValue::Array(overwrite_paths)),
        ("overwrite_top_paths", JsonValue::Array(overwrite_top_paths)),
        ("create_count", create_count),
        ("create", strs(&a.creates)),
        ("verified_count", verified_count),
        ("relink_count", relink_count),
        ("relinks", strs(&a.relinks)),
        ("protected_by_boundary", pairs(&a.protected_by_boundary)),
        ("inert_by_boundary", pairs(&a.inert_by_boundary)),
        ("gone", JsonValue::Array(gone)),
        ("escaped", JsonValue::Array(escaped)),
        ("boundary_escaped", JsonValue::Array(boundary_escaped)),
        (
            "directories",
            JsonValue::Object(JsonObject::from([
                ("emptied", strs(&a.emptied_dirs)),
                (
                    "kept",
                    JsonValue::Array(
                        a.kept_dirs
                            .iter()
                            .map(|(p, n)| {
                                Ok(JsonValue::Object(JsonObject::from([
                                    ("path", JsonValue::from(p.as_str())),
                                    ("remaining", usize_int(*n)?),
                                ])))
                            })
                            .collect::<Result<Vec<_>, CheckpointError>>()?,
                    ),
                ),
            ])),
        ),
        ("orphan_staging", strs(&a.orphan_staging)),
        ("directory_collisions", strs(&a.directory_collisions)),
        ("cannot_tell_deletes", JsonValue::Array(cannot_tell)),
        ("blocked_writes", JsonValue::Array(blocked)),
        ("write_refused", JsonValue::Array(write_refused)),
        (
            "root_override",
            match &a.root_override {
                Some(r) => JsonValue::Object(JsonObject::from([
                    (
                        "expected_root_id",
                        JsonValue::from(r.expected_root_id.as_str()),
                    ),
                    ("actual_root_id", JsonValue::from(r.actual_root_id.as_str())),
                ])),
                None => JsonValue::Null,
            },
        ),
    ])))
}

/// Exact frozen `describeOutcome`/CLI announcement object. The broader Rust
/// evidence projection above retains safety-expansion rows for library users;
/// this projection preserves the JavaScript public wire without recomputing
/// any measured fact.
pub fn frozen_announcement_json(
    a: &Announcement,
    root_override: Option<&JsonValue>,
) -> Result<JsonValue, CheckpointError> {
    let broad = announcement_json(a)?;
    let object = broad.as_object().expect("announcement object");
    let get = |key: &str| object.get(key).cloned().unwrap_or(JsonValue::Null);
    let kept = object
        .get("directories")
        .and_then(JsonValue::as_object)
        .and_then(|directories| directories.get("kept"))
        .cloned()
        .unwrap_or_else(|| JsonValue::Array(vec![]));
    Ok(JsonValue::Object(JsonObject::from([
        ("count", get("count")),
        ("total_bytes", get("total_bytes")),
        ("targets", get("targets")),
        ("top_paths", get("top_paths")),
        (
            "protected_by_boundary",
            JsonValue::Array(
                a.protected_by_boundary
                    .iter()
                    .map(|(path, boundary)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(path.as_str())),
                            ("boundary", JsonValue::from(boundary.as_str())),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "inert_by_boundary",
            JsonValue::Array(
                a.inert_by_boundary
                    .iter()
                    .map(|(path, _)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", JsonValue::from(path.as_str())),
                            ("reason", JsonValue::from("protected boundary")),
                        ]))
                    })
                    .collect(),
            ),
        ),
        ("gone", get("gone")),
        ("escaped", get("escaped")),
        ("boundary_escaped", get("boundary_escaped")),
        ("directories", get("directory_collisions")),
        ("orphan_staging", get("orphan_staging")),
        ("overwrite_count", get("overwrite_count")),
        ("overwrite_bytes", get("overwrite_bytes")),
        ("overwrite", get("overwrite")),
        ("overwrite_top_paths", get("overwrite_top_paths")),
        ("create_count", get("create_count")),
        ("create", get("create")),
        ("verified_count", get("verified_count")),
        ("relink_count", get("relink_count")),
        ("blocked", get("blocked_writes")),
        (
            "write_refused",
            JsonValue::Array(
                a.write_refused
                    .iter()
                    .zip(
                        object
                            .get("write_refused")
                            .and_then(JsonValue::as_array)
                            .into_iter()
                            .flatten(),
                    )
                    .map(|(typed, broad)| match &typed.kind {
                        RefusalKind::OutsideRoot(resolved) => {
                            JsonValue::Object(JsonObject::from([
                                ("path", JsonValue::from(typed.path.as_str())),
                                ("state", JsonValue::from("escaped")),
                                ("resolved", JsonValue::from(resolved.display().to_string())),
                            ]))
                        }
                        _ => broad.clone(),
                    })
                    .collect(),
            ),
        ),
        ("emptied_dirs", strs(&a.emptied_dirs)),
        ("emptied_dirs_kept", kept),
        ("root", get("root")),
        (
            "root_override",
            root_override.cloned().unwrap_or(JsonValue::Null),
        ),
    ])))
}

fn pairs(items: &[(String, String)]) -> JsonValue {
    JsonValue::Array(
        items
            .iter()
            .map(|(l, r)| {
                JsonValue::Object(JsonObject::from([
                    ("path", JsonValue::from(l.as_str())),
                    ("reason", JsonValue::from(r.as_str())),
                ]))
            })
            .collect(),
    )
}

/// The typed unusual/cannot-tell verdict, serialized with the ASSESSMENT'S
/// OWN semantics (frozen assessDeleteSet): never_captured lists delete
/// targets ABSENT from the captured set; it is NULL only when the set
/// could not be read AND it mattered (cannot_tell). An empty delete set
/// always yields [] — absence of targets is never an unreadable answer.
pub fn assessment_json(a: &Assessment) -> Result<JsonValue, CheckpointError> {
    let reasons = JsonValue::Array(
        a.reasons
            .iter()
            .map(|(code, detail)| {
                JsonValue::Object(JsonObject::from([
                    ("code", JsonValue::from(code.as_str())),
                    ("detail", JsonValue::from(detail.as_str())),
                ]))
            })
            .collect(),
    );
    let never_captured = if a.cannot_tell {
        JsonValue::Null
    } else {
        JsonValue::Array(
            a.never_captured
                .iter()
                .map(|p| JsonValue::from(p.as_str()))
                .collect(),
        )
    };
    Ok(JsonValue::Object(JsonObject::from([
        ("unusual", JsonValue::Bool(a.unusual)),
        ("cannot_tell", JsonValue::Bool(a.cannot_tell)),
        ("reasons", reasons),
        ("never_captured", never_captured),
    ])))
}

use crate::CheckpointError;
