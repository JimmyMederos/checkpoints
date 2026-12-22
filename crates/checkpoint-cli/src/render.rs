//! The text surfaces, one renderer per verb so terminal and `--json` can
//! never disagree about what an answer says. Each function reads the SAME
//! payload `--json` would print.

use checkpoint_format::{js_string_via_number as tpl, JsonValue};
use checkpoint_history::graph::GraphDetail;
use checkpoint_history::window::{render_hide_window, WindowReceipt};

use crate::emit::bytes;

// ---- ECMAScript template/coercion helpers --------------------------------------------

fn field<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    value.as_object().and_then(|object| object.get(key))
}

/// `${v}` where the key may be absent (ECMAScript `undefined`).
fn tpl_undefined(value: Option<&JsonValue>) -> String {
    value.map(tpl).unwrap_or_else(|| "undefined".to_string())
}

/// `String.prototype.padEnd`, measured in UTF-16 code units.
fn pad_end(s: &str, width: usize) -> String {
    let len = s.encode_utf16().count();
    if len >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - len))
    }
}

/// `String.prototype.padStart` (spaces), measured in UTF-16 code units.
fn pad_start(s: &str, width: usize) -> String {
    let len = s.encode_utf16().count();
    if len >= width {
        s.to_string()
    } else {
        format!("{}{s}", " ".repeat(width - len))
    }
}

/// `id.slice(0, 8)` — UTF-16 code units; record ids and hashes are ASCII.
fn serial8(id: &str) -> String {
    id.encode_utf16()
        .take(8)
        .collect::<Vec<u16>>()
        .into_iter()
        .map(|u| char::from_u32(u as u32).unwrap_or('\u{FFFD}'))
        .collect()
}

/// `renderGraph`'s `serial(id)`: non-strings render "?".
fn serial(value: &JsonValue) -> String {
    match value.as_str() {
        Some(id) => serial8(id),
        None => "?".to_string(),
    }
}

/// Rebuild the typed receipt from the wire form so the ONE renderer
/// (`checkpoint_history::window::render_hide_window`) serves both the
/// library caller and this JSON boundary.
fn window_from_json(value: &JsonValue) -> WindowReceipt {
    let int = |key: &str| -> usize {
        field(value, key).and_then(JsonValue::as_int).unwrap_or(0) as usize
    };
    WindowReceipt {
        window_ms: field(value, "window_ms")
            .and_then(JsonValue::as_int)
            .unwrap_or(0) as f64,
        applied: field(value, "applied")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        considered: int("considered"),
        shown: int("shown"),
        hidden: int("hidden"),
        undated: int("undated"),
    }
}

// ---- heads -------------------------------------------------------------------

/// The `heads` case lines.
pub fn heads_lines(listing: &JsonValue) -> Vec<String> {
    let mut lines = Vec::new();
    for head in field(listing, "heads")
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
    {
        let divergence = field(head, "divergence");
        let diverged = match divergence.and_then(|d| d.as_object()) {
            Some(d) => {
                let base = d.get("base");
                let ahead = d.get("ahead").and_then(JsonValue::as_int).unwrap_or(0);
                let behind = d.get("behind").and_then(JsonValue::as_int).unwrap_or(0);
                let against = field(listing, "against")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("main");
                // Only a line that has its own checkpoints past the meeting
                // point parted from `against` there; a head that is simply
                // behind (or ahead) names no point, which would be itself.
                match base {
                    Some(base) if !base.is_null() && ahead != 0 && behind != 0 => format!(
                        "  {ahead} ahead, {behind} behind {against} (parted at {})",
                        serial(base)
                    ),
                    Some(base) if !base.is_null() && ahead != 0 => {
                        format!("  {ahead} ahead of {against}")
                    }
                    Some(base) if !base.is_null() && behind != 0 => {
                        format!("  {behind} behind {against}")
                    }
                    _ => String::new(),
                }
            }
            None => String::new(),
        };
        let cost = match field(head, "retained_bytes") {
            Some(JsonValue::Int(retained)) => {
                let exclusive = field(head, "exclusive_bytes")
                    .and_then(JsonValue::as_int)
                    .map_or("unknown".to_string(), |own| bytes(own as f64));
                format!(
                    "  {} retained ({exclusive} only here)",
                    bytes(*retained as f64),
                )
            }
            _ => "  size unknown (see `ckpt verify`)".to_string(),
        };
        let current = field(head, "current")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let name = field(head, "name")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        // `head.short_serial ?? head.tip_state`
        let serial_or_state = match field(head, "short_serial") {
            Some(value) if !value.is_null() => tpl(value),
            _ => field(head, "tip_state")
                .map(tpl)
                .unwrap_or_else(|| "undefined".to_string()),
        };
        let pinned = if field(head, "promoted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            "  [pinned]"
        } else {
            ""
        };
        // A name longer than the column still gets room before the serial.
        let name_column = if name.encode_utf16().count() >= 28 {
            format!("{name}  ")
        } else {
            pad_end(name, 28)
        };
        lines.push(format!(
            "{} {}{}{}{}{}",
            if current { "*" } else { " " },
            name_column,
            serial_or_state,
            diverged,
            cost,
            pinned
        ));
    }
    lines
}

// ---- log ---------------------------------------------------------------------

/// Why the log stopped, in the user's words — three states, never two. A
/// `--limit` cut is not a prune and is never worded as one.
fn log_stop_lines(result: &JsonValue) -> Vec<String> {
    match field(result, "stop_reason").and_then(JsonValue::as_str) {
        Some("pruned") => vec![
            String::new(),
            "history is INCOMPLETE past the pruned point above".to_string(),
        ],
        Some("damaged") => vec![
            String::new(),
            "history cannot be followed past the damaged checkpoint above; the newer ones are \
             unaffected (`ckpt verify` lists everything that is damaged)"
                .to_string(),
        ],
        Some("limit") => vec![
            String::new(),
            format!(
                "stopped at --limit {} — there is older history past this point, and nothing has been collected; raise --limit to see it",
                field(result, "limit").map(tpl).unwrap_or_default()
            ),
        ],
        _ => Vec::new(),
    }
}

/// What follows the `log` rows: why the log stopped, and the 30-day window.
pub(crate) fn log_footer(result: &JsonValue) -> Vec<String> {
    let mut lines = log_stop_lines(result);
    if let Some(window) = field(result, "window") {
        lines.extend(render_hide_window(&window_from_json(window)));
    }
    lines
}

/// Characters that may not appear in a message or be shown as themselves:
/// control characters (Cc) other than a newline, line and paragraph
/// separators (Zl, Zp), and the format (Cf) characters that reorder, hide or
/// break text: bidi embeddings, overrides and isolates (U+202A-202E,
/// U+2066-2069 and the deprecated U+206A-206F), the zero-width space U+200B,
/// the invisible operators U+2060-2064, U+FEFF, the tag characters, and the
/// few scripts' prefix marks. Kept, because they are part of real text: the
/// zero-width joiner and non-joiner U+200D and U+200C (emoji sequences;
/// Persian, Indic and Arabic-script words), the strong direction marks
/// LRM, RLM and ALM (U+200E, U+200F, U+061C: they set how neutral characters
/// resolve beside Hebrew or Arabic and neither override nor embed anything),
/// and the soft hyphen U+00AD (a hyphenation hint that moves nothing). The
/// table is explicit so it does not depend on a Unicode version.
pub(crate) fn is_hidden_or_control(c: char) -> bool {
    if c == '\n' {
        return false;
    }
    if c.is_control() {
        return true;
    }
    matches!(
        c as u32,
        0x0600..=0x0605
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B
            | 0x2028..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// A person's message on one line: control characters (an escape sequence
/// in a stored message must not drive the terminal) become `?`, and a message
/// with more lines shows the first and an ellipsis.
pub(crate) fn one_line(message: &str) -> String {
    let mut lines = message.lines();
    let first: String = lines
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if is_hidden_or_control(c) { '?' } else { c })
        .collect();
    if lines.next().is_some() {
        format!("{first} ...")
    } else {
        first
    }
}

/// `message: ...` for `show`, every line of it, control characters shown as
/// `?`.
fn message_lines(message: &str) -> Vec<String> {
    message
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let line: String = line
                .chars()
                .map(|c| if is_hidden_or_control(c) { '?' } else { c })
                .collect();
            if index == 0 {
                format!("message: {line}")
            } else {
                format!("         {line}")
            }
        })
        .collect()
}

// ---- journal -----------------------------------------------------------------

/// The `journal` case lines. THE JOURNAL IS THE RECOVERY SURFACE, so it
/// shows REWINDS, not just mints.
pub fn journal_lines(view: &JsonValue) -> Vec<String> {
    let entries = field(view, "history")
        .and_then(JsonValue::as_array)
        .unwrap_or(&[]);
    let mut lines: Vec<String> = entries
        .iter()
        .map(|entry| {
            let rewind = field(entry, "rewind")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            let reversible = field(entry, "reversible")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false);
            format!(
                "{}  {}  {}{}{}",
                pad_start(&tpl_undefined(field(entry, "seq")), 3),
                tpl_undefined(field(entry, "ts")),
                if rewind { "REWIND  " } else { "" },
                tpl_undefined(field(entry, "summary")),
                if reversible || rewind {
                    ""
                } else {
                    "  (not reversible)"
                }
            )
        })
        .collect();
    if entries.iter().any(|entry| {
        field(entry, "rewind")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
    }) {
        lines.push(String::new());
        lines.push(
            "REWIND moved a head BACKWARD. A checkpoint the head was rewound past keeps its id and its"
                .to_string(),
        );
        lines.push(
            "content, but may no longer be named by any head — `ckpt fork <id> <name> --yes` gives it one."
                .to_string(),
        );
    }
    if let Some(damaged) = field(view, "damaged_lines").and_then(JsonValue::as_array) {
        let numbers: Vec<String> = damaged.iter().map(tpl).collect();
        lines.push(String::new());
        lines.push(format!(
            "INCOMPLETE: line {} of the journal file cannot be read, and what it said is not in \
             this list (`ckpt verify` says what is wrong)",
            numbers.join(", ")
        ));
    }
    if let Some(window) = field(view, "window") {
        lines.extend(render_hide_window(&window_from_json(window)));
    }
    lines
}

// ---- show --------------------------------------------------------------------

/// The `show` case lines.
pub fn show_lines(result: &JsonValue) -> Vec<String> {
    let record = field(result, "record").cloned().unwrap_or(JsonValue::Null);
    let parents = field(&record, "parents")
        .and_then(JsonValue::as_array)
        .map(|parents| {
            parents
                .iter()
                .map(|parent| parent.as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let mut lane_keys: Vec<String> = field(&record, "lanes")
        .and_then(JsonValue::as_object)
        .map(|lanes| lanes.keys().map(str::to_string).collect())
        .unwrap_or_default();
    // `Object.keys(...).sort()` — ECMAScript default sort is UTF-16 code-unit order.
    lane_keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));

    let mut lines = vec![
        format!(
            "checkpoint {} ({})",
            tpl_undefined(field(&record, "short_serial")),
            tpl_undefined(field(&record, "id"))
        ),
        format!(
            "ts: {}   parents: {}",
            tpl_undefined(field(&record, "ts")),
            if parents.is_empty() {
                "(root)"
            } else {
                &parents
            }
        ),
        format!(
            "lanes: {}",
            if lane_keys.is_empty() {
                "(none)".to_string()
            } else {
                lane_keys.join(", ")
            }
        ),
    ];
    if let Some(message) = field(&record, "message").and_then(JsonValue::as_str) {
        lines.extend(message_lines(message));
    }
    let capture = field(result, "capture");
    if let Some(capture) = capture.filter(|c| !c.is_null()) {
        lines.push(format!(
            "env capture {} taken {}",
            tpl_undefined(field(capture, "capture_id")),
            tpl_undefined(field(capture, "captured_at"))
        ));
    }
    for notice in field(result, "restore_plan")
        .and_then(|p| field(p, "notices"))
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
    {
        let loud = field(notice, "level").and_then(JsonValue::as_str) == Some("loud");
        lines.push(format!(
            "{} {}",
            if loud { "!!" } else { "--" },
            tpl_undefined(field(notice, "message"))
        ));
    }
    for notice in capture
        .and_then(|c| field(c, "notices"))
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
    {
        lines.push(format!("!! {}", tpl_undefined(field(notice, "message"))));
    }
    lines
}

// ---- graph -------------------------------------------------------------------

/// The subway map as text. ONE RENDERER, so the CLI's sentences and
/// `--json` cannot drift about what the graph says.
pub fn render_graph(graph: &JsonValue) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let int = |value: Option<&JsonValue>| value.and_then(JsonValue::as_int).unwrap_or(0);

    let summary = field(graph, "summary").cloned().unwrap_or(JsonValue::Null);
    let checkpoints = int(field(&summary, "checkpoints"));
    let line_count = int(field(&summary, "lines"));
    let fork_points = int(field(&summary, "fork_points"));
    lines.push(format!(
        "{checkpoints} checkpoints, {line_count} save file{}, {fork_points} fork point{}",
        if line_count == 1 { "" } else { "s" },
        if fork_points == 1 { "" } else { "s" }
    ));
    lines.push(String::new());

    for line in field(graph, "lines")
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
    {
        let marker = if field(line, "current")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            "*"
        } else {
            " "
        };
        let forked_at = field(line, "forked_at").filter(|v| !v.is_null());
        let from = if let Some(forked_at) = forked_at {
            format!(
                "forked from {} at {}",
                tpl_undefined(field(line, "forked_from_line")),
                serial(forked_at)
            )
        } else if field(line, "stop_reason").and_then(JsonValue::as_str) == Some("pruned") {
            "history PRUNED below this line".to_string()
        } else {
            "from the root".to_string()
        };
        let tip = match field(line, "tip_serial") {
            Some(value) if !value.is_null() => tpl(value),
            _ => tpl_undefined(field(line, "tip_state")),
        };
        let pinned = if field(line, "promoted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            "  [pinned]"
        } else {
            ""
        };
        lines.push(format!(
            "{} {} {} saves  tip {}  {}{}",
            marker,
            pad_end(
                field(line, "name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or(""),
                24
            ),
            pad_start(&tpl_undefined(field(line, "checkpoints")), 4),
            tip,
            from,
            pinned
        ));
    }

    let unnamed = field(graph, "unnamed").cloned().unwrap_or(JsonValue::Null);
    if int(field(&unnamed, "checkpoints")) > 0 {
        let complete = field(&unnamed, "complete")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        lines.push(String::new());
        if complete {
            lines.push(format!(
                "{} checkpoint(s) are reachable from NO head — real content the picker cannot show you.",
                int(field(&unnamed, "checkpoints"))
            ));
        } else {
            let cut = field(&unnamed, "cut_by_pruned_lines")
                .and_then(JsonValue::as_array)
                .map(|rows| {
                    rows.iter()
                        .map(|row| row.as_str().unwrap_or("").to_string())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            lines.push(format!(
                "{} checkpoint(s) are reached by no READABLE line. {} stop{} at a PRUNED record, so whether these sit above it cannot be told from this store.",
                int(field(&unnamed, "checkpoints")),
                cut.join(", "),
                if cut.len() == 1 { "s" } else { "" }
            ));
        }
        let tips = field(&unnamed, "tips")
            .and_then(JsonValue::as_array)
            .unwrap_or(&[]);
        lines.push(format!(
            "Start from: {}{}",
            tips.iter()
                .take(4)
                .map(serial)
                .collect::<Vec<_>>()
                .join(", "),
            if tips.len() > 4 {
                format!(", ... ({} tips)", tips.len())
            } else {
                String::new()
            }
        ));
        lines.push("`ckpt fork <id> <name> --yes` gives one a name again.".to_string());
    }

    if int(field(&summary, "pruned")) > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{} node(s) are PRUNED — pointed at, bytes gone. The history above them is incomplete.",
            int(field(&summary, "pruned"))
        ));
    }
    if int(field(&summary, "ambiguous_serials")) > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{} short serial(s) are no longer unique in this store — pasting one into --at will be REFUSED as ambiguous; use the full id.",
            int(field(&summary, "ambiguous_serials"))
        ));
    }

    for node in field(graph, "nodes")
        .and_then(JsonValue::as_array)
        .unwrap_or(&[])
    {
        let names = match field(node, "heads").and_then(JsonValue::as_array) {
            Some(heads) if !heads.is_empty() => format!(
                "  <- {}",
                heads
                    .iter()
                    .map(|head| head.as_str().unwrap_or("").to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ => String::new(),
        };
        let mut marks = String::new();
        if field(node, "fork_point")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            marks.push_str("  [fork]");
        }
        if field(node, "promoted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
        {
            marks.push_str("  [pinned]");
        }
        if field(node, "age").and_then(JsonValue::as_str) == Some("older-than-window") {
            marks.push_str("  [older than the 30-day window]");
        }
        if field(node, "state").and_then(JsonValue::as_str) == Some("present") {
            let node_line = field(node, "line")
                .and_then(JsonValue::as_str)
                .unwrap_or("(unnamed)");
            let lanes = field(node, "lanes")
                .and_then(JsonValue::as_array)
                .map(|lanes| {
                    lanes
                        .iter()
                        .map(|lane| lane.as_str().unwrap_or("").to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            lines.push(format!(
                "  {}  {}  {} [{}]{}{}",
                tpl_undefined(field(node, "short_serial")),
                tpl_undefined(field(node, "ts")),
                pad_end(node_line, 18),
                if lanes.is_empty() { "-" } else { &lanes },
                names,
                marks
            ));
        } else {
            lines.push(format!(
                "  {}  PRUNED (bytes collected by retention){}",
                serial(&field(node, "id").cloned().unwrap_or(JsonValue::Null)),
                names
            ));
        }
    }

    // WHAT THE BUDGET TOOK, SAID OUT LOUD. A view that silently drops rows is
    // the defect the hide window's own comment records; a budget is not an
    // excuse.
    let budget = field(graph, "budget").cloned().unwrap_or(JsonValue::Null);
    let detail_requested = field(graph, "detail_requested").and_then(JsonValue::as_str);
    if detail_requested == Some(GraphDetail::Lines.as_str()) {
        // MUTANT:graph-calls-a-zoom-out-a-budget-cut — a requested zoom-out
        // is NOT a budget cut.
        lines.push(String::new());
        lines.push(format!(
            "per-checkpoint rows omitted by --detail lines ({} checkpoints) — --detail full shows them.",
            int(field(&budget, "nodes_total"))
        ));
    } else if int(field(&budget, "nodes_dropped")) > 0 {
        lines.push(String::new());
        lines.push(format!(
            "{} of {} checkpoint rows are not shown — they did not fit in {} bytes. Every line, fork point and save file above is complete; raise --budget for the rest.",
            int(field(&budget, "nodes_dropped")),
            int(field(&budget, "nodes_total")),
            int(field(&budget, "requested_bytes"))
        ));
    }
    if field(&budget, "met").and_then(JsonValue::as_bool) == Some(false) {
        lines.push(String::new());
        lines.push(format!(
            "the {}-byte budget could not be met: the save files, fork points and the {} row(s) this view will not drop come to {} bytes.",
            int(field(&budget, "requested_bytes")),
            int(field(&budget, "nodes_shown")),
            int(field(&budget, "actual_bytes"))
        ));
    }
    lines
}

#[cfg(test)]
mod message_tests {
    use super::*;

    #[test]
    fn a_stored_message_cannot_reorder_hide_or_break_the_terminal() {
        // Joiners and direction marks are text and pass through.
        assert_eq!(
            one_line(
                "\u{1F468}\u{200D}\u{1F469} \u{645}\u{200C}\u{6CC} \u{200E}x\u{200F} co\u{AD}op"
            ),
            "\u{1F468}\u{200D}\u{1F469} \u{645}\u{200C}\u{6CC} \u{200E}x\u{200F} co\u{AD}op"
        );
        let hostile = "a\u{202e}b\u{2066}c\u{200b}d\u{feff}e\u{2028}f\u{1b}[31mg\u{e0041}h";
        let shown = one_line(hostile);
        assert!(shown.chars().all(|c| !is_hidden_or_control(c)), "{shown:?}");
        assert_eq!(shown, "a?b?c?d?e?f?[31mg?h");
        let lines = message_lines(hostile);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].chars().all(|c| !is_hidden_or_control(c)),
            "{:?}",
            lines[0]
        );
        // Text in any script, emoji and newlines are kept.
        assert_eq!(
            one_line("caf\u{e9} \u{65e5}\u{672c} \u{1f642}"),
            "caf\u{e9} \u{65e5}\u{672c} \u{1f642}"
        );
        assert_eq!(
            message_lines("one\ntwo"),
            vec!["message: one", "         two"]
        );
        assert_eq!(one_line("one\ntwo"), "one ...");
    }
}

#[cfg(test)]
mod heads_tests {
    use super::*;

    fn row(id: &str, base: &str, ahead: i64, behind: i64) -> String {
        let listing = checkpoint_format::parse_json(&format!(
            r#"{{"against":"main","heads":[{{"name":"side","checkpoint_id":"{id}",
               "short_serial":"{id}","divergence":{{"base":"{base}","ahead":{ahead},
               "behind":{behind},"complete":true}}}}]}}"#
        ))
        .unwrap();
        heads_lines(&listing).remove(0)
    }

    #[test]
    fn divergence_names_a_parting_point_only_when_both_lines_moved() {
        // A head that main moved past is behind it; it did not part from
        // itself ("+0/-1 from <its own serial>").
        let behind = row("270c4295", "270c4295", 0, 1);
        assert!(behind.contains("1 behind main"), "{behind}");
        assert!(
            !behind.contains("from") && !behind.contains("parted"),
            "{behind}"
        );
        let ahead = row("aaaaaaaa", "270c4295", 2, 0);
        assert!(ahead.contains("2 ahead of main"), "{ahead}");
        let both = row("aaaaaaaa", "270c4295", 1, 3);
        assert!(
            both.contains("1 ahead, 3 behind main (parted at 270c4295)"),
            "{both}"
        );
        let same = row("270c4295", "270c4295", 0, 0);
        assert!(
            !same.contains("ahead") && !same.contains("behind"),
            "{same}"
        );
    }
}
