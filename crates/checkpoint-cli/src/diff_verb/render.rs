use std::borrow::Cow;
use std::fmt::Write;

use checkpoint_format::parse::js_number_to_string;
use checkpoint_format::{JsonObject, JsonValue};

use crate::render::is_hidden_or_control;

/// Escape a text field so literal escape spellings stay distinguishable.
pub(super) fn escape_text(text: &str) -> Cow<'_, str> {
    escape_with(text, false)
}

/// Escape one line of file content: as [`escape_text`], except that a tab
/// is shown as itself, so tab-indented source still reads as it does in the
/// file. A tab cannot move the cursor off the line or hide what follows it.
pub(crate) fn escape_content(text: &str) -> Cow<'_, str> {
    escape_with(text, true)
}

fn escape_with(text: &str, keep_tabs: bool) -> Cow<'_, str> {
    let needs_escape = |ch: char| {
        !(keep_tabs && ch == '\t') && (matches!(ch, '\\' | '\n') || is_hidden_or_control(ch))
    };
    let Some(first) = text.find(needs_escape) else {
        return Cow::Borrowed(text);
    };
    let mut escaped = String::with_capacity(text.len());
    escaped.push_str(&text[..first]);
    for ch in text[first..].chars() {
        match ch {
            '\t' if keep_tabs => escaped.push(ch),
            '\\' => escaped.push_str(r"\\"),
            ch if ch.is_control() => {
                write!(escaped, "\\x{:02x}", u32::from(ch)).expect("writing to a String");
            }
            ch if is_hidden_or_control(ch) => {
                write!(escaped, "\\u{{{:X}}}", u32::from(ch)).expect("writing to a String");
            }
            ch => escaped.push(ch),
        }
    }
    Cow::Owned(escaped)
}

pub(super) fn render_diff(result: &JsonValue) -> Vec<String> {
    if field_str(result, "form") == Some("fork") {
        return render_fork(result);
    }
    let mut lines = Vec::new();
    let from = object_field(result, "from");
    let to = object_field(result, "to");
    let from_ref = escape_text(str_field(from, "ref").unwrap_or(""));
    let target = if str_field(to, "kind") == Some("tree") {
        format!(
            "your working tree at {}",
            escape_text(str_field(to, "root").unwrap_or(""))
        )
    } else {
        format!("\"{}\"", escape_text(str_field(to, "ref").unwrap_or("")))
    };
    lines.push(format!("\"{from_ref}\" -> {target}"));
    let summary = object_field(result, "summary");
    let mut summary_line = format!(
        "{} file(s) differ: {} added, {} removed, {} changed, {} mode-only",
        int_field(summary, "files_differing"),
        int_field(summary, "added"),
        int_field(summary, "removed"),
        int_field(summary, "changed"),
        int_field(summary, "mode_only")
    );
    if !matches!(summary.get("unchanged"), Some(JsonValue::Null) | None) {
        summary_line.push_str(&format!("; {} unchanged", int_field(summary, "unchanged")));
    }
    let ignored = int_field(summary, "ignored_at_capture");
    if ignored != 0 {
        summary_line.push_str(&format!(
            "; {ignored} path(s) present here but IGNORED when that checkpoint was taken, so it has no opinion about them"
        ));
    }
    lines.push(summary_line);
    push_selectors(result, &mut lines);
    lines.push(String::new());
    for row in array_field(result, "files") {
        let status = field_str(row, "status").unwrap_or("");
        lines.push(format!(
            "{} {}{}",
            status_mark(status),
            escape_text(field_str(row, "path").unwrap_or("")),
            size_suffix(row)
        ));
        push_hunks(row, "  ", &mut lines);
        if let Some(note) = hunk_note(row) {
            lines.push(format!("  -- {}", escape_text(&note)));
        }
    }
    if array_field(result, "files").is_empty() {
        lines.push("nothing differs between these two.".to_string());
    }
    lines.extend(budget_footer(result));
    lines
}

fn render_fork(result: &JsonValue) -> Vec<String> {
    let from = object_field(result, "from");
    let to = object_field(result, "to");
    let a = format!("\"{}\"", escape_text(str_field(from, "ref").unwrap_or("")));
    let b = format!("\"{}\"", escape_text(str_field(to, "ref").unwrap_or("")));
    let fork = object_field(result, "fork");
    let relationship = str_field(fork, "relationship").unwrap_or("");
    let serial = str_field(fork, "base")
        .map(|id| &id[..id.len().min(12)])
        .unwrap_or("?");
    if relationship == "same" {
        return vec![format!(
            "{a} and {b} are the SAME checkpoint ({serial}) — these two lines have not parted, so there is nothing between them."
        )];
    }
    let mut lines = Vec::new();
    if relationship == "ancestor" || relationship == "descendant" {
        let (behind, ahead, distance) = if relationship == "ancestor" {
            (&a, &b, int_field(fork, "distance_b"))
        } else {
            (&b, &a, int_field(fork, "distance_a"))
        };
        lines.push(format!(
            "{behind} is {distance} save(s) BEHIND {ahead} on the same line — they have not parted. Everything below is what {ahead} did since."
        ));
    } else {
        lines.push(format!(
            "{a} and {b} parted at {serial} — {} save(s) on {a}, {} on {b} since.",
            int_field(fork, "distance_a"),
            int_field(fork, "distance_b")
        ));
    }
    let summary = object_field(result, "summary");
    lines.push(format!(
        "{} file(s) touched: {} DIVERGED, {} only on {a}, {} only on {b}, {} changed the SAME way on both; {} unchanged",
        int_field(summary, "files_differing"),
        int_field(summary, "diverged"),
        int_field(summary, "only_a"),
        int_field(summary, "only_b"),
        int_field(summary, "same_change"),
        int_field(summary, "unchanged")
    ));
    push_selectors(result, &mut lines);
    lines.push(String::new());
    let mut rows: Vec<&JsonValue> = array_field(result, "files").iter().collect();
    rows.sort_by(|left, right| {
        rank(left).cmp(&rank(right)).then_with(|| {
            field_str(left, "path")
                .unwrap_or("")
                .encode_utf16()
                .cmp(field_str(right, "path").unwrap_or("").encode_utf16())
        })
    });
    for row in rows {
        let changed = array_field(row, "changed_on");
        let diverged = bool_field(row, "diverged");
        let mark = if diverged {
            "!!"
        } else if changed.len() == 2 {
            "=="
        } else {
            " ~"
        };
        let note = if diverged {
            "  DIVERGED — both lines changed it, differently".to_string()
        } else if changed.len() == 2 {
            "  both lines made the SAME change — nothing to decide".to_string()
        } else {
            let side = changed.first().and_then(JsonValue::as_str).unwrap_or("");
            format!("  changed on {} only", if side == "a" { &a } else { &b })
        };
        lines.push(format!(
            "{mark} {}{note}",
            escape_text(field_str(row, "path").unwrap_or(""))
        ));
        let identical = bool_field(row, "identical_change");
        for (key, label) in [("a", &a), ("b", &b)] {
            if identical && key == "b" {
                continue;
            }
            let Some(side) = row
                .as_object()
                .and_then(|o| o.get(key))
                .filter(|v| !v.is_null())
            else {
                continue;
            };
            let label = if identical {
                format!("{a} and {b}")
            } else {
                label.to_string()
            };
            lines.push(format!(
                "   {label}: {}{}",
                field_str(side, "status").unwrap_or(""),
                side_sizes(row, side)
            ));
            push_hunks(side, "     ", &mut lines);
            let mut side_with_from = side.as_object().cloned().unwrap_or_default();
            side_with_from.set(
                "from",
                row.as_object()
                    .and_then(|o| o.get("base"))
                    .cloned()
                    .unwrap_or(JsonValue::Null),
            );
            if let Some(note) = hunk_note(&JsonValue::Object(side_with_from)) {
                lines.push(format!("     -- {}", escape_text(&note)));
            }
        }
    }
    if array_field(result, "files").is_empty() {
        lines.push("neither line has changed a file since they parted.".to_string());
    }
    if int_field(summary, "diverged") > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{} file(s) DIVERGED — both lines changed them differently. This verb DETECTS that and stops there: nothing here merges anything. `ckpt take <ref> -- <paths>` copies whole files from one line into your tree.",
            int_field(summary, "diverged")
        ));
    }
    lines.extend(budget_footer(result));
    lines
}

fn push_selectors(result: &JsonValue, lines: &mut Vec<String>) {
    let selectors = array_field(result, "selectors");
    if !selectors.is_empty() {
        lines.push(format!(
            "matching: {}",
            selectors
                .iter()
                .map(|v| match v.as_str() {
                    Some("") => Cow::Borrowed("."),
                    Some(s) => escape_text(s),
                    None => Cow::Borrowed(""),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
}

pub(crate) fn push_hunks(row: &JsonValue, indent: &str, lines: &mut Vec<String>) {
    for hunk in array_field(row, "hunks") {
        lines.push(format!(
            "{indent}{}",
            field_str(hunk, "header").unwrap_or("")
        ));
        for line in array_field(hunk, "lines") {
            let sign = match field_str(line, "t") {
                Some("add") => "+",
                Some("del") => "-",
                _ => " ",
            };
            let text = escape_content(field_str(line, "text").unwrap_or(""));
            lines.push(format!("{indent}{sign}{text}"));
        }
    }
}

fn hunk_note(row: &JsonValue) -> Option<String> {
    let hunks = array_field(row, "hunks");
    let state = field_str(row, "hunks_state").unwrap_or("");
    let more = int_field(object(row), "more_changes");
    if !hunks.is_empty() && (state == "truncated" || (state == "replaced" && more > 0)) {
        return Some(format!(
            "{}{more} more changed line(s) in this file are not shown — the per-file row budget stops here",
            if state == "replaced" { "shown as a whole-file REPLACEMENT (too different to align line by line); " } else { "" }
        ));
    }
    if !hunks.is_empty() || state == "not-requested" {
        return None;
    }
    let from = object_field(row, "from");
    let to = object_field(row, "to");
    match state {
        "binary" => Some(format!(
            "BINARY: {} — {} -> {} bytes, {} -> {}",
            field_str(row, "hunks_detail").unwrap_or("no lines to show"),
            nullable_int(from, "size"), nullable_int(to, "size"), short(str_field(from, "hash")), short(str_field(to, "hash"))
        )),
        "no-content-change" => Some("the content is identical; only the file mode differs".to_string()),
        "dropped-by-budget" => Some("the changed lines for this file did not fit the budget — name it after `--` to see them".to_string()),
        "content-gone" | "unreadable" => field_str(row, "hunks_detail").map(str::to_string),
        "too-large" => Some(format!("too large to diff by line ({}) — {} -> {} bytes", field_str(row, "hunks_detail").unwrap_or(""), nullable_int(from, "size"), nullable_int(to, "size"))),
        "too-many-lines" => Some("too many lines to diff (over the line ceiling) — sizes and hashes above are the answer for this one".to_string()),
        "replaced" => Some("these two versions share too little to align line by line, so this is shown as a whole-file REPLACEMENT rather than an edit".to_string()),
        "complete" => Some("no line changes to show".to_string()),
        _ => None,
    }
}

fn budget_footer(result: &JsonValue) -> Vec<String> {
    let budget = object_field(result, "budget");
    if bool_field_obj(budget, "met") && int_field(budget, "hunks_dropped") == 0 {
        return Vec::new();
    }
    vec![String::new(), format!(
        "-- the changed lines for {} file(s) did not fit in the {}-byte budget and were dropped; every file is still listed above. Name the ones you want after `--`, or raise --budget.",
        int_field(budget, "hunks_dropped"), number_field(budget, "requested_bytes")
    )]
}

fn size_suffix(row: &JsonValue) -> String {
    let status = field_str(row, "status").unwrap_or("");
    let from = object_field(row, "from");
    let to = object_field(row, "to");
    match status {
        "added" => format!(" ({} bytes, new)", nullable_int(to, "size")),
        "removed" => format!(" ({} bytes, gone from here)", nullable_int(from, "size")),
        "mode-only" => format!(
            " (same content; mode {} -> {})",
            octal(from.get("mode")),
            octal(to.get("mode"))
        ),
        _ => format!(
            " ({} -> {} bytes)",
            nullable_int(from, "size"),
            nullable_int(to, "size")
        ),
    }
}

fn side_sizes(row: &JsonValue, side: &JsonValue) -> String {
    let status = field_str(side, "status").unwrap_or("");
    let base = object_field(row, "base");
    let to = object_field(side, "to");
    match status {
        "removed" => format!(" ({} bytes at the fork, gone)", nullable_int(base, "size")),
        "added" => format!(" ({} bytes, new since the fork)", nullable_int(to, "size")),
        "mode-only" => format!(
            " (same content; mode {} -> {})",
            octal(base.get("mode")),
            octal(to.get("mode"))
        ),
        _ => format!(
            " ({} -> {} bytes)",
            nullable_int(base, "size"),
            nullable_int(to, "size")
        ),
    }
}

fn status_mark(status: &str) -> &'static str {
    match status {
        "added" => "+",
        "removed" => "-",
        "mode-only" => "m",
        _ => "~",
    }
}
fn rank(row: &JsonValue) -> u8 {
    if bool_field(row, "diverged") {
        0
    } else if array_field(row, "changed_on").len() == 2 {
        1
    } else {
        2
    }
}
fn octal(value: Option<&JsonValue>) -> String {
    value
        .and_then(JsonValue::as_int)
        .map_or_else(|| "(none recorded)".to_string(), |v| format!("0{v:o}"))
}
fn short(value: Option<&str>) -> &str {
    value.map(|v| &v[..v.len().min(12)]).unwrap_or("(none)")
}
fn nullable_int(object: &JsonObject, key: &str) -> String {
    object
        .get(key)
        .and_then(JsonValue::as_int)
        .map_or_else(|| "?".to_string(), |v| v.to_string())
}
fn number_field(object: &JsonObject, key: &str) -> String {
    match object.get(key) {
        Some(JsonValue::Int(v)) => v.to_string(),
        Some(JsonValue::ApiNumber(v)) => js_number_to_string(v.get()),
        _ => "0".to_string(),
    }
}
fn object(value: &JsonValue) -> &JsonObject {
    match value.as_object() {
        Some(object) => object,
        None => empty_object(),
    }
}
fn object_field<'a>(value: &'a JsonValue, key: &str) -> &'a JsonObject {
    match value
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(JsonValue::as_object)
    {
        Some(object) => object,
        None => empty_object(),
    }
}
fn empty_object() -> &'static JsonObject {
    static EMPTY: std::sync::OnceLock<JsonObject> = std::sync::OnceLock::new();
    EMPTY.get_or_init(JsonObject::new)
}
fn array_field<'a>(value: &'a JsonValue, key: &str) -> &'a [JsonValue] {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
}
fn field_str<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    value
        .as_object()
        .and_then(|o| o.get(key))
        .and_then(JsonValue::as_str)
}
fn str_field<'a>(object: &'a JsonObject, key: &str) -> Option<&'a str> {
    object.get(key).and_then(JsonValue::as_str)
}
fn int_field(object: &JsonObject, key: &str) -> i64 {
    object.get(key).and_then(JsonValue::as_int).unwrap_or(0)
}
fn bool_field(value: &JsonValue, key: &str) -> bool {
    value.as_object().is_some_and(|o| bool_field_obj(o, key))
}
fn bool_field_obj(object: &JsonObject, key: &str) -> bool {
    object
        .get(key)
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
}
