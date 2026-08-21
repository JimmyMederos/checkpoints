//! The recovery receipt — byte-exact `JSON.stringify(receipt, null, 1)`
//! from `recover.mjs:176-193`: ONE-space indent, fixed key order
//! (`checkpoint, id, captured_at, entries, files, links, bytes, corrupt,
//! bad, out`), `bad` sliced to 10 while `corrupt` counts all. The CL-17
//! privileged-mode members (`privileged_modes_allowed`,
//! `privileged_modes_stripped`) render between `bad` and `out` ONLY when
//! they have something to say — an honest run's key set is untouched.
//!
//! `checkpoint-format`'s `stringify_json` is the campaign's one COMPACT
//! `JSON.stringify` serializer (no indent support); this module is the
//! pretty-printer the receipt contract needs, sharing the same escaping
//! table (quote/backslash, the five named control escapes, `\u00XX`
//! lowercase below U+0020, everything else — including U+2028/U+2029 and
//! non-ASCII — raw).

use checkpoint_format::{stringify_json, JsonValue};

/// One counted per-entry failure (`{path, error}` — this key order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadEntry {
    pub path: String,
    pub error: String,
}

/// The receipt payload. `captured_at` is `None` when the manifest payload
/// does not carry the key at all: `JSON.stringify` DROPS an `undefined`
/// object member, so the key is omitted then (JSON `null`, by contrast,
/// renders as `null` — a different byte stream, kept distinct here).
///
/// The CL-17 privileged-mode members are CONDITIONAL (like `captured_at`):
/// `privileged_modes_allowed` renders only when the operator armed
/// `--allow-privileged-modes`, and `privileged_modes_stripped` renders when
/// entries were stripped (always, when armed). On an honest manifest with
/// no privileged bits and no flag, neither key exists and the receipt is
/// byte-identical to the script's fixed key order.
#[derive(Debug, Clone)]
pub struct Receipt {
    pub checkpoint: String,
    pub id: String,
    pub captured_at: Option<JsonValue>,
    pub entries: usize,
    pub files: u64,
    pub links: u64,
    pub bytes: u64,
    pub bad: Vec<BadEntry>,
    /// Entries whose manifest mode carried setuid/setgid bits that recovery
    /// stripped (CL-17). Zero when none — the key renders only when this is
    /// nonzero or the override is armed.
    pub privileged_modes_stripped: u64,
    /// The operator armed `--allow-privileged-modes` (CL-17): privileged
    /// bits were applied verbatim. Rendered prominently when armed.
    pub privileged_modes_allowed: bool,
    /// Effective operator raises of the operation-wide walk roles
    /// (`walk-dirs`/`walk-entries`/`walk-records`/`walk-record-bytes`,
    /// sixth-audit BLOCKER 2), as `(role, raised ceiling)` pairs sorted by
    /// role. Renders as the conditional `budget_overrides` object member
    /// between the CL-17 members and `out` ONLY when non-empty (the CL-17
    /// pattern): an honest run at calibrated defaults has no such key, and
    /// its receipt stays byte-identical to the script's fixed key order.
    pub budget_overrides: Vec<(String, u64)>,
    /// The resolved `--out` path when writing happened (`out && !verifyOnly
    /// ? out : null`).
    pub out: Option<String>,
}

impl Receipt {
    /// `corrupt` counts ALL failures; only the first 10 render in `bad`.
    pub fn corrupt(&self) -> usize {
        self.bad.len()
    }
}

/// JS `JSON.stringify` string escaping (see the module doc).
fn write_json_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Render a `captured_at` value. Scalars render in place; a (format-locked-
/// away) array/object renders COMPACT via the shared serializer —
/// classified non-contractual: minted manifests always carry an ISO string.
fn render_captured_at(value: &JsonValue) -> String {
    match value {
        JsonValue::Str(s) => {
            let mut out = String::new();
            write_json_string(s, &mut out);
            out
        }
        JsonValue::Int(n) => n.to_string(),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Null => "null".to_string(),
        other => stringify_json(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// The exact stdout of a recovery run, minus the trailing newline
/// (`console.log` adds it; `cli::run` uses `println!`).
pub fn render_receipt(receipt: &Receipt) -> String {
    let mut out = String::from("{");
    let mut first = true;
    let member = |key: &str, value: String, out: &mut String, first: &mut bool| {
        if !*first {
            out.push(',');
        }
        *first = false;
        out.push_str("\n ");
        write_json_string(key, out);
        out.push_str(": ");
        out.push_str(&value);
    };
    {
        let quoted = |s: &str| {
            let mut v = String::new();
            write_json_string(s, &mut v);
            v
        };
        member(
            "checkpoint",
            quoted(&receipt.checkpoint),
            &mut out,
            &mut first,
        );
        member("id", quoted(&receipt.id), &mut out, &mut first);
        if let Some(captured_at) = &receipt.captured_at {
            member(
                "captured_at",
                render_captured_at(captured_at),
                &mut out,
                &mut first,
            );
        }
        member("entries", receipt.entries.to_string(), &mut out, &mut first);
        member("files", receipt.files.to_string(), &mut out, &mut first);
        member("links", receipt.links.to_string(), &mut out, &mut first);
        member("bytes", receipt.bytes.to_string(), &mut out, &mut first);
        member(
            "corrupt",
            receipt.corrupt().to_string(),
            &mut out,
            &mut first,
        );
        member("bad", render_bad(&receipt.bad), &mut out, &mut first);
        // CL-17 members sit between `bad` and `out`, and only when they
        // have something to say (see the struct doc) — an honest run's
        // receipt keeps the script's exact key set.
        if receipt.privileged_modes_allowed {
            member(
                "privileged_modes_allowed",
                "true".to_string(),
                &mut out,
                &mut first,
            );
            member(
                "privileged_modes_stripped",
                receipt.privileged_modes_stripped.to_string(),
                &mut out,
                &mut first,
            );
        } else if receipt.privileged_modes_stripped > 0 {
            member(
                "privileged_modes_stripped",
                receipt.privileged_modes_stripped.to_string(),
                &mut out,
                &mut first,
            );
        }
        // BLOCKER 2 receipt visibility: armed walk-role overrides render
        // only when there are any (same conditional-member pattern).
        if !receipt.budget_overrides.is_empty() {
            member(
                "budget_overrides",
                render_budget_overrides(&receipt.budget_overrides),
                &mut out,
                &mut first,
            );
        }
        member(
            "out",
            receipt
                .out
                .as_deref()
                .map(&quoted)
                .unwrap_or_else(|| "null".to_string()),
            &mut out,
            &mut first,
        );
    }
    out.push_str("\n}");
    out
}

/// `"bad": [...]` at receipt-member depth: array items indent 2, their
/// members indent 3 — the depth arithmetic of `JSON.stringify(…, null, 1)`.
fn render_bad(bad: &[BadEntry]) -> String {
    let shown = &bad[..bad.len().min(10)];
    if shown.is_empty() {
        return "[]".to_string();
    }
    let mut out = String::from("[");
    for (index, entry) in shown.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("\n  {\n   ");
        write_json_string("path", &mut out);
        out.push_str(": ");
        write_json_string(&entry.path, &mut out);
        out.push_str(",\n   ");
        write_json_string("error", &mut out);
        out.push_str(": ");
        write_json_string(&entry.error, &mut out);
        out.push_str("\n  }");
    }
    out.push_str("\n ]");
    out
}

/// `"budget_overrides": {...}` at receipt-member depth: object keys indent
/// 2, the closing brace indents 1 — the `JSON.stringify(…, null, 1)` depth
/// arithmetic.
fn render_budget_overrides(overrides: &[(String, u64)]) -> String {
    let mut out = String::from("{");
    for (index, (role, bytes)) in overrides.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str("\n  ");
        write_json_string(role, &mut out);
        out.push_str(": ");
        out.push_str(&bytes.to_string());
    }
    out.push_str("\n }");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Receipt {
        Receipt {
            checkpoint: "0007".to_string(),
            id: "f84d2a1bc3e4".repeat(5) + "f84d", // 64 hex chars
            captured_at: Some(JsonValue::from("2026-08-21T02:00:00.000Z")),
            entries: 3,
            files: 3,
            links: 0,
            bytes: 42,
            bad: Vec::new(),
            privileged_modes_stripped: 0,
            privileged_modes_allowed: false,
            budget_overrides: Vec::new(),
            out: Some("/tmp/rebuilt".to_string()),
        }
    }

    #[test]
    fn receipt_key_order_and_one_space_indent_are_exact() {
        let receipt = sample();
        let rendered = render_receipt(&receipt);
        let expected = format!("{{\n \"checkpoint\": \"0007\",\n \"id\": \"{}\",\n \"captured_at\": \"2026-08-21T02:00:00.000Z\",\n \"entries\": 3,\n \"files\": 3,\n \"links\": 0,\n \"bytes\": 42,\n \"corrupt\": 0,\n \"bad\": [],\n \"out\": \"/tmp/rebuilt\"\n}}", receipt.id);
        assert_eq!(rendered, expected);
    }

    #[test]
    fn bad_entries_indent_three_and_slice_to_ten() {
        let mut receipt = sample();
        receipt.captured_at = None;
        receipt.out = None;
        receipt.bad = (0..12)
            .map(|index| BadEntry {
                path: format!("f{index}"),
                error: format!("e{index}"),
            })
            .collect();
        let rendered = render_receipt(&receipt);
        // corrupt counts all 12; bad renders 10.
        assert!(rendered.contains("\n \"corrupt\": 12,\n"));
        assert!(!rendered.contains("\"f10\""), "bad must slice to 10");
        assert!(rendered.contains("\"f9\""));
        // No captured_at key at all (undefined is dropped by JSON.stringify).
        assert!(!rendered.contains("captured_at"));
        assert!(rendered.contains("\n \"out\": null\n"));
        // Exact nested shape of one bad entry.
        assert!(rendered.contains("[\n  {\n   \"path\": \"f0\",\n   \"error\": \"e0\"\n  },"));
        assert!(rendered.contains("}\n ]"));
    }

    #[test]
    fn privileged_mode_members_render_only_when_they_have_something_to_say() {
        // Default + nothing stripped: the script's exact key set (asserted
        // byte-exactly by the order test above).
        let mut receipt = sample();
        receipt.privileged_modes_stripped = 2;
        let rendered = render_receipt(&receipt);
        assert!(rendered.contains("\n \"privileged_modes_stripped\": 2,\n"));
        assert!(!rendered.contains("privileged_modes_allowed"));
        // The CL-17 members sit between bad and out.
        let bad_at = rendered.find("\n \"bad\":").unwrap();
        let stripped_at = rendered.find("privileged_modes_stripped").unwrap();
        let out_at = rendered.find("\n \"out\":").unwrap();
        assert!(bad_at < stripped_at && stripped_at < out_at);

        let mut receipt = sample();
        receipt.privileged_modes_allowed = true;
        let rendered = render_receipt(&receipt);
        assert!(rendered.contains("\n \"privileged_modes_allowed\": true,\n"));
        assert!(rendered.contains("\n \"privileged_modes_stripped\": 0,\n"));
    }

    #[test]
    fn budget_overrides_render_only_when_armed() {
        // Default: no such key (the byte-exact order test above proves the
        // honest key set).
        assert!(!render_receipt(&sample()).contains("budget_overrides"));

        let mut receipt = sample();
        receipt.budget_overrides = vec![("walk-records".to_string(), 131072)];
        let rendered = render_receipt(&receipt);
        assert!(
            rendered.contains("\n \"budget_overrides\": {\n  \"walk-records\": 131072\n },\n"),
            "{rendered}"
        );
        // The member sits between bad and out.
        let bad_at = rendered.find("\n \"bad\":").unwrap();
        let overrides_at = rendered.find("budget_overrides").unwrap();
        let out_at = rendered.find("\n \"out\":").unwrap();
        assert!(bad_at < overrides_at && overrides_at < out_at);
    }

    #[test]
    fn escaping_is_json_stringify_exact() {
        let mut receipt = sample();
        receipt.checkpoint = "a\"b\\c\u{1}\u{1f}\u{2028}é😀".to_string();
        let rendered = render_receipt(&receipt);
        assert!(
            rendered.contains("\"a\\\"b\\\\c\\u0001\\u001f\u{2028}é😀\""),
            "escaping drifted: {rendered}"
        );
    }
}
