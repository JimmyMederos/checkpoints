use checkpoint_format::value::JsonValue;

use crate::jsval::field;

use super::{
    FINDING_SAMPLE, OBJECT_BLOB, OBJECT_RECORD, VERIFY_DAMAGED, VERIFY_INTACT,
    VERIFY_UNKNOWN_SCHEMA,
};
const HEADLINE_INTACT: &str = "INTACT — every object read back exactly as it was written";
const HEADLINE_DAMAGED: &str = "DAMAGED — this store did not answer for all of its bytes";
const HEADLINE_CANNOT_TELL: &str =
    "CANNOT TELL — some questions could not be answered, so nothing is being claimed";

fn headline(state: &str) -> &str {
    match state {
        VERIFY_INTACT => HEADLINE_INTACT,
        VERIFY_DAMAGED => HEADLINE_DAMAGED,
        VERIFY_UNKNOWN_SCHEMA => "UNKNOWN SCHEMA — this version cannot verify every store member",
        _ => HEADLINE_CANNOT_TELL,
    }
}

/// `formatBytes`: `{:.1}` except whole bytes, "?" for non-finite (the
/// integer model never produces it — kept for shape parity).
pub(super) fn format_bytes(count: i64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = count as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{count} B")
    } else {
        format!("{value:.1} {}", units[unit])
    }
}

fn utf16_prefix(text: &str, units: usize) -> String {
    let mut taken = 0;
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if taken + width > units {
            end = index;
            break;
        }
        taken += width;
    }
    text[..end].to_string()
}

/// `short(finding)`: `kind:id12` plus the path (the half a person reads) or
/// the lane name.
fn short(finding: &JsonValue) -> String {
    let id = match field(finding, "id") {
        Some(value) => crate::jsval::js_string(value),
        None => String::new(),
    };
    let kind = field(finding, "kind")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let name = if kind == OBJECT_BLOB || kind == OBJECT_RECORD {
        utf16_prefix(&id, 12)
    } else {
        id
    };
    let path = field(finding, "path").and_then(JsonValue::as_str);
    let lane = field(finding, "lane").and_then(JsonValue::as_str);
    let references = field(finding, "references").and_then(JsonValue::as_int);
    let suffix = if let Some(covers) = field(finding, "covers").and_then(JsonValue::as_str) {
        format!(" (file list: {covers})")
    } else if let Some(path) = path {
        if references.is_some_and(|count| count > 1) {
            format!(
                " {path} (+{} more path(s) with these exact bytes)",
                references.unwrap_or(0) - 1
            )
        } else {
            format!(" {path}")
        }
    } else if let Some(lane) = lane {
        format!(" ({lane} lane)")
    } else {
        String::new()
    };
    format!("{kind}:{name}{suffix}")
}

/// `renderVerify(verdict)` — the text report, rendered FROM the verdict
/// object (one derivation, so terminal and JSON cannot disagree).
pub(super) fn render_verify(verdict: &JsonValue) -> Vec<String> {
    let state = field(verdict, "state")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let store = field(verdict, "store")
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    let checked = field(verdict, "checked")
        .cloned()
        .unwrap_or(JsonValue::Null);
    let counts = field(verdict, "counts").cloned().unwrap_or(JsonValue::Null);
    let orphans = field(verdict, "orphans")
        .cloned()
        .unwrap_or(JsonValue::Null);
    // journal state is reported inside counts/findings, not separately.
    let num = |value: &JsonValue, key: &str| -> i64 {
        field(value, key).and_then(JsonValue::as_int).unwrap_or(0)
    };
    let read_data = field(verdict, "read_data")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);

    let mut lines = vec![format!("{store}: {}", headline(state))];
    lines.push(format!(
        "checked {} record(s), {} head(s), {} object(s){}",
        num(&checked, "records"),
        num(&checked, "heads"),
        num(&checked, "objects"),
        if read_data {
            format!(
                " — {} read and re-hashed",
                format_bytes(num(&checked, "bytes_read"))
            )
        } else {
            " — CONTENTS NOT READ (--quick): presence only, which is why nothing here says intact"
                .to_string()
        }
    ));
    lines.push(format!(
        "verdicts: intact {} · damaged {} · cannot-tell {} · retired {}",
        num(&counts, "intact"),
        num(&counts, "damaged"),
        num(&counts, "cannot-tell"),
        num(&counts, "retired")
    ));
    if num(&counts, VERIFY_UNKNOWN_SCHEMA) > 0 {
        lines.push(format!(
            "unknown schema: {} finding(s)",
            num(&counts, VERIFY_UNKNOWN_SCHEMA)
        ));
    }
    if num(&counts, "retired") > 0 {
        lines.push(format!(
            "{} object(s) are gone BY RETENTION, which the sweep's own receipts account for. That is the collector working, not damage.",
            num(&counts, "retired")
        ));
    }
    let orphan_unreadable = field(&orphans, "unreadable").and_then(JsonValue::as_str);
    if let Some(unreadable) = orphan_unreadable {
        lines.push(format!("orphans: NOT COUNTED — {unreadable}"));
    } else if num(&orphans, "objects") > 0 {
        lines.push(format!(
            "orphans: {} object(s), {} referenced by nothing — the collector's business, not damage (ckpt gc)",
            num(&orphans, "objects"),
            format_bytes(num(&orphans, "bytes"))
        ));
    }

    let findings = field(verdict, "findings")
        .and_then(JsonValue::as_array)
        .map(|rows| rows.to_vec())
        .unwrap_or_default();
    if !findings.is_empty() {
        lines.push(String::new());
        for finding in findings.iter().take(FINDING_SAMPLE) {
            let fstate = field(finding, "state")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let q = field(finding, "q")
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let detail = field(finding, "detail").and_then(JsonValue::as_str);
            lines.push(format!(
                "  [{fstate}] {q} {}{}",
                short(finding),
                detail.map(|d| format!(" — {d}")).unwrap_or_default()
            ));
        }
        if findings.len() > FINDING_SAMPLE {
            lines.push(format!(
                "  ... and {} more (--json carries every one)",
                findings.len() - FINDING_SAMPLE
            ));
        }
    }

    lines.push(String::new());
    if state == VERIFY_INTACT {
        lines.push(
            if num(&counts, "retired") > 0 {
                "Every object still here was read and hashed back to its own address, and what is gone is gone on purpose. Nothing here is a claim about your working tree — that is what ckpt diff answers."
            } else {
                "Every referenced object was read and hashed back to its own address. Nothing here is a claim about your working tree — that is what ckpt diff answers."
            }
            .to_string(),
        );
    } else if state == VERIFY_DAMAGED {
        lines.push("A damaged object cannot be repaired from inside this store: restore from a copy, or take the checkpoints that still verify. Nothing was moved, deleted or quarantined by this run.".to_string());
        let findings = field(verdict, "findings").and_then(JsonValue::as_array);
        if findings.is_some_and(|rows| rows.iter().any(|row| field(row, "covers").is_some())) {
            lines.push("A part of a file list is the exception: the next `ckpt save` of a directory that still has the files it lists, as they were, writes it anew for every checkpoint that uses it.".to_string());
        }
    } else if state == VERIFY_UNKNOWN_SCHEMA {
        lines.push("Nothing above says this store is damaged. Part of it was written by a newer version of ckpt in a schema this one cannot read: use that newer version to verify it. Nothing was changed by this run.".to_string());
    } else {
        lines.push(format!(
            "Nothing above says this store is damaged. It says these questions could not be answered{}.",
            if read_data {
                ""
            } else {
                " because --quick did not read the contents"
            }
        ));
    }
    lines
}
