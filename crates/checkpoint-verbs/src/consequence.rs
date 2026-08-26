//! The machine-readable consequence shapes the ceremony refusals carry.
//!
//! These are EXPLICIT CONTRACTS (Wave-3 review P1): a refusal's
//! `consequence` object is what a CLI/agent reads instead of parsing
//! prose, so it carries the FULL measured announcement and assessment —
//! the same objects `render_announcement` prints — plus the sentence,
//! the verb's identity fields, and `capture_notices` (empty until
//! capture provenance is wired, declared in GATE4-WAVE3-PLAN.md).

use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_restore::announce::{Announcement, Assessment};

fn str(v: &str) -> JsonValue {
    JsonValue::Str(v.to_string())
}

fn int(v: u64) -> JsonValue {
    JsonValue::Int(v as i64)
}

fn opt_int(v: Option<u64>) -> JsonValue {
    match v {
        Some(n) => int(n),
        None => JsonValue::Null,
    }
}

/// The measured delete/write plan, field-complete (`renderAnnouncement`'s
/// input object, serialized).
pub fn announcement_json(a: &Announcement) -> JsonValue {
    let rows = |items: &[String]| JsonValue::Array(items.iter().map(|p| str(p)).collect());
    let pairs = |items: &[(String, String)]| {
        JsonValue::Array(
            items
                .iter()
                .map(|(l, r)| JsonValue::Array(vec![str(l), str(r)]))
                .collect(),
        )
    };
    JsonValue::Object(JsonObject::from([
        ("root", str(&a.root)),
        (
            "deletes",
            JsonValue::Array(
                a.deletes
                    .iter()
                    .map(|d| {
                        JsonValue::Object(JsonObject::from([
                            ("path", str(&d.path)),
                            ("size", int(d.size)),
                            ("is_link", JsonValue::Bool(d.is_link)),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "overwrites",
            JsonValue::Array(
                a.overwrites
                    .iter()
                    .map(|o| {
                        JsonValue::Object(JsonObject::from([
                            ("path", str(&o.path)),
                            ("bytes_at_risk", int(o.bytes_at_risk)),
                            ("new_size", opt_int(o.new_size)),
                            ("is_link", JsonValue::Bool(o.is_link)),
                        ]))
                    })
                    .collect(),
            ),
        ),
        ("creates", rows(&a.creates)),
        ("relinks", rows(&a.relinks)),
        ("verified_count", int(a.verified_count as u64)),
        ("emptied_dirs", rows(&a.emptied_dirs)),
        (
            "kept_dirs",
            JsonValue::Array(
                a.kept_dirs
                    .iter()
                    .map(|(p, n)| JsonValue::Array(vec![str(p), int(*n as u64)]))
                    .collect(),
            ),
        ),
        ("gone_deletes", rows(&a.gone_deletes)),
        (
            "escaped_deletes",
            pairs(
                &a.escaped_deletes
                    .iter()
                    .map(|(p, r)| (p.clone(), r.display().to_string()))
                    .collect::<Vec<_>>(),
            ),
        ),
        (
            "boundary_escaped_deletes",
            pairs(
                &a.boundary_escaped_deletes
                    .iter()
                    .map(|(p, b, r)| (format!("{b}:{p}"), r.display().to_string()))
                    .collect::<Vec<_>>(),
            ),
        ),
        ("directory_collisions", rows(&a.directory_collisions)),
        (
            "cannot_tell_deletes",
            JsonValue::Array(
                a.cannot_tell_deletes
                    .iter()
                    .map(|(p, e)| {
                        JsonValue::Object(JsonObject::from([
                            ("path", str(p)),
                            ("code", str(e.code)),
                            ("message", str(&e.message)),
                            ("detail", JsonValue::Object(e.detail.clone())),
                        ]))
                    })
                    .collect(),
            ),
        ),
        ("orphan_staging", rows(&a.orphan_staging)),
        ("protected_by_boundary", pairs(&a.protected_by_boundary)),
        ("inert_by_boundary", pairs(&a.inert_by_boundary)),
        (
            "blocked_writes",
            JsonValue::Array(
                a.blocked_writes
                    .iter()
                    .map(|b| {
                        JsonValue::Object(JsonObject::from([
                            ("path", str(&b.path)),
                            ("resolved", str(&b.resolved.display().to_string())),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "write_refused",
            JsonValue::Array(
                a.write_refused
                    .iter()
                    .map(|r| {
                        JsonValue::Object(JsonObject::from([
                            ("path", str(&r.path)),
                            (
                                "kind",
                                str(&match &r.kind {
                                    checkpoint_restore::announce::RefusalKind::OutsideRoot(resolved) => {
                                        format!("outside-root:{}", resolved.display())
                                    }
                                    checkpoint_restore::announce::RefusalKind::Boundary {
                                        boundary,
                                        resolved,
                                    } => {
                                        format!("boundary:{boundary}:{}", resolved.display())
                                    }
                                    checkpoint_restore::announce::RefusalKind::ContentUnmeasurableButWritable(e) => {
                                        format!("content-unmeasurable:{}", e.code)
                                    }
                                    checkpoint_restore::announce::RefusalKind::StructuralRefusal(e) => {
                                        format!("structural:{}", e.code)
                                    }
                                }),
                            ),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "root_override",
            match &a.root_override {
                Some(r) => JsonValue::Object(JsonObject::from([
                    ("expected_root_id", str(&r.expected_root_id)),
                    ("actual_root_id", str(&r.actual_root_id)),
                ])),
                None => JsonValue::Null,
            },
        ),
    ]))
}

/// The typed unusual/cannot-tell verdict over the delete set.
pub fn assessment_json(a: &Assessment) -> JsonValue {
    JsonValue::Object(JsonObject::from([
        ("unusual", JsonValue::Bool(a.unusual)),
        ("cannot_tell", JsonValue::Bool(a.cannot_tell)),
        (
            "reasons",
            JsonValue::Array(
                a.reasons
                    .iter()
                    .map(|(code, detail)| {
                        JsonValue::Object(JsonObject::from([
                            ("code", str(code)),
                            ("detail", str(detail)),
                        ]))
                    })
                    .collect(),
            ),
        ),
        (
            "never_captured",
            JsonValue::Array(a.never_captured.iter().map(|p| str(p)).collect()),
        ),
    ]))
}
