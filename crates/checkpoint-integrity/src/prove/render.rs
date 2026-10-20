use super::readback::count_of;

use checkpoint_format::value::JsonValue;

use crate::verify::format_bytes;

use super::{
    ENTRY_CANNOT_TELL, ENTRY_MATCHED, ENTRY_MISSING, ENTRY_SAMPLE, ENTRY_WRONG_BYTES, NOT_PROVED,
    PROVED, PROVE_CANNOT_TELL,
};
pub(super) const HEADLINE_PROVED: &str = "PROVED — every file came back byte-for-byte";
const HEADLINE_NOT_PROVED: &str = "NOT PROVED — the restore did not reproduce this checkpoint";
const HEADLINE_CANNOT_TELL: &str =
    "CANNOT TELL — some entries could not be checked, so nothing is being claimed";

/// `renderProve(result)` — the receipt, rendered FROM the result: one
/// derivation, terminal and GUI (`prove-verb.mjs:400-426`).
pub(super) fn render_prove(result: &JsonValue) -> Vec<String> {
    let object = result.as_object();
    let get = |key: &str| object.and_then(|o| o.get(key));
    let state = get("state").and_then(JsonValue::as_str).unwrap_or("");
    let checkpoint = get("checkpoint").and_then(JsonValue::as_object);
    let serial = checkpoint
        .and_then(|c| c.get("short_serial"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .or_else(|| {
            checkpoint
                .and_then(|c| c.get("id"))
                .and_then(JsonValue::as_str)
                .map(|id| id.chars().take(12).collect())
        })
        .unwrap_or_default();
    let target = get("target").and_then(JsonValue::as_str).unwrap_or("");
    let kept = get("kept") == Some(&JsonValue::Bool(true));
    let temporary = get("temporary") == Some(&JsonValue::Bool(true));
    let entries = get("entries").and_then(JsonValue::as_object);
    let total = entries
        .and_then(|e| e.get("total"))
        .and_then(JsonValue::as_int)
        .unwrap_or(0);
    let bytes_read = entries
        .and_then(|e| e.get("bytes"))
        .and_then(JsonValue::as_int)
        .unwrap_or(0);

    let mut lines = vec![
        match state {
            PROVED => HEADLINE_PROVED.to_string(),
            NOT_PROVED => HEADLINE_NOT_PROVED.to_string(),
            PROVE_CANNOT_TELL => HEADLINE_CANNOT_TELL.to_string(),
            other => other.to_string(),
        },
        format!(
            "checkpoint {serial} restored into {target}{}",
            if kept {
                " (KEPT — delete it yourself)"
            } else if temporary {
                " (deleted after this run)"
            } else {
                ""
            }
        ),
        format!(
            "{total} manifest {}: {} matched, {} wrong bytes, {} missing, {} cannot-tell — {} read back and re-hashed",
            if total == 1 { "entry" } else { "entries" },
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_MATCHED),
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_WRONG_BYTES),
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_MISSING),
            count_of(get("counts").unwrap_or(&JsonValue::Null), ENTRY_CANNOT_TELL),
            format_bytes(bytes_read),
        ),
    ];
    // A scratch the run could not remove is a full copy of the project left
    // on disk; the receipt must not say "deleted" and move on.
    if let Some(failed) = get("cleanup_failed").and_then(JsonValue::as_object) {
        lines.push(format!(
            "WARNING: the scratch copy of the project at {} could NOT be removed ({}) — delete it yourself",
            failed.get("path").and_then(JsonValue::as_str).unwrap_or(target),
            failed.get("error").and_then(JsonValue::as_str).unwrap_or("unknown error"),
        ));
    }
    let empty: Vec<JsonValue> = Vec::new();
    let findings = get("findings")
        .and_then(JsonValue::as_array)
        .unwrap_or(&empty);
    if !findings.is_empty() {
        lines.push(String::new());
        for finding in findings.iter().take(ENTRY_SAMPLE) {
            let finding = finding.as_object();
            let state = finding
                .and_then(|f| f.get("state"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let path = finding
                .and_then(|f| f.get("path"))
                .and_then(JsonValue::as_str)
                .unwrap_or("");
            let detail = finding
                .and_then(|f| f.get("detail"))
                .and_then(JsonValue::as_str)
                .map(|detail| format!(" — {detail}"))
                .unwrap_or_default();
            lines.push(format!("  [{state}] {path}{detail}"));
        }
        if findings.len() > ENTRY_SAMPLE {
            lines.push(format!(
                "  ... and {} more (--json carries every one)",
                findings.len() - ENTRY_SAMPLE
            ));
        }
    }
    if let Some(tree) = get("tree").and_then(JsonValue::as_object) {
        let num = |key: &str| tree.get(key).and_then(JsonValue::as_int).unwrap_or(0);
        let unreadable = num("unreadable");
        lines.push(String::new());
        lines.push(format!(
            "against your working tree at {}: {} file(s) already identical, {} different, {} not there{} — checkpoint diff shows the lines",
            tree.get("root").and_then(JsonValue::as_str).unwrap_or(""),
            num("same"),
            num("differs"),
            num("absent"),
            if unreadable > 0 {
                format!(", {unreadable} unreadable")
            } else {
                String::new()
            },
        ));
    }
    lines.push(String::new());
    lines.push(
        match state {
            PROVED => "Nothing in your working tree was read for the restore and nothing there was written. This ran the same planner and executor `restore-files` runs, so what it proves is what will happen.",
            NOT_PROVED => "This checkpoint does NOT come back whole. `checkpoint verify` reads the store's objects and will say whether the bytes behind these entries are damaged or gone.",
            _ => "Nothing above says this checkpoint is damaged — it says these entries could not be checked here.",
        }
        .to_string(),
    );
    lines
}
