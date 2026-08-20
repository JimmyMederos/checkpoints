//! The 30-day hide window on history views — `history-window.mjs`.
//!
//! The window is a VIEW: nothing is removed from disk, hidden rows are
//! counted and announced, it is applied AFTER the caller's limit selection
//! (never before — the announced count is exactly what `--all` reveals), and
//! a row it cannot date is SHOWN, never hidden. The clock is injected: a
//! missing clock refuses `history/no-clock` rather than reading one.

use checkpoint_format::parse::js_number_to_string;
use checkpoint_format::{JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::js::js_round;
use crate::text::parse_iso_ms;

/// 30 days, Jimmy's approved number for the history views
/// (`HISTORY_HIDE_WINDOW_MS`). A default, not a policy: deliberately no
/// config key and no env var.
pub const HISTORY_HIDE_WINDOW_MS: f64 = 30.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// How old a row is, as a named verdict (`classifyAge`). The wire strings
/// are pinned — they surface as graph summary keys and node `age` labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgeVerdict {
    /// Within the window — shown.
    Within,
    /// Older than the window — hidden from the default view, still on disk.
    Older,
    /// Age unknown — SHOWN, and counted so the reason is stated.
    Undated,
}

impl AgeVerdict {
    /// The pinned wire string (`within-window` / `older-than-window` /
    /// `undated`).
    pub fn as_str(self) -> &'static str {
        match self {
            AgeVerdict::Within => "within-window",
            AgeVerdict::Older => "older-than-window",
            AgeVerdict::Undated => "undated",
        }
    }
}

/// How old is this row, as a named verdict (`classifyAge`).
///
/// The boundary is STRICT (`>`): a row exactly at the window edge is WITHIN.
/// `ts` is parsed with the strict-ISO port of `Date.parse` (see
/// [`parse_iso_ms`] — the register-#24 fail-closed ruling); anything else is
/// undated, and undated is always shown.
pub fn classify_age(ts: Option<&JsonValue>, now: f64, window_ms: Option<f64>) -> AgeVerdict {
    let window_ms = window_ms.unwrap_or(HISTORY_HIDE_WINDOW_MS);
    let text = match ts {
        Some(JsonValue::Str(s)) if !s.is_empty() => s,
        _ => return AgeVerdict::Undated, // MUTANT:window-hides-what-it-cannot-date
    };
    let Some(at) = parse_iso_ms(text) else {
        return AgeVerdict::Undated; // MUTANT:window-hides-unparseable-ts
    };
    if now - at > window_ms {
        AgeVerdict::Older
    } else {
        AgeVerdict::Within
    }
}

/// The receipt for the cut (`applyHideWindow`'s `window` field), as the JS
/// object with its exact key order.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowReceipt {
    pub window_ms: f64,
    pub applied: bool,
    pub considered: usize,
    pub shown: usize,
    pub hidden: usize,
    pub undated: usize,
}

impl WindowReceipt {
    pub fn to_json(&self) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("window_ms", JsonValue::Int(self.window_ms as i64)),
            ("applied", JsonValue::Bool(self.applied)),
            ("considered", JsonValue::Int(self.considered as i64)),
            ("shown", JsonValue::Int(self.shown as i64)),
            ("hidden", JsonValue::Int(self.hidden as i64)),
            ("undated", JsonValue::Int(self.undated as i64)),
        ]))
    }
}

/// Apply the hide window to rows the caller has ALREADY selected
/// (`applyHideWindow` with the default `tsOf = row?.ts ?? null`). Returns
/// the rows to render and the receipt. `all: true` renders everything and
/// still reports what the cut WOULD have hidden.
///
/// Rows are arbitrary JS values in the engine; the verdict reads `row.ts`
/// with `?.` semantics (a non-object row is undated).
pub fn apply_hide_window(
    rows: &[JsonValue],
    now: f64,
    all: bool,
    window_ms: Option<f64>,
) -> Result<(Vec<JsonValue>, WindowReceipt), Error> {
    let window_ms = window_ms.unwrap_or(HISTORY_HIDE_WINDOW_MS);
    // A VIEW WITH NO CLOCK REFUSES. It does not read one.
    if !now.is_finite() {
        // MUTANT:window-reads-the-wall-clock
        return Err(refusal(
            "history/no-clock",
            "the history hide window needs an injected clock; it does not read one",
            JsonObject::from([(
                "recover",
                JsonValue::from(
                    "pass `now` (epoch milliseconds) — the store injects it from the clock it was opened with",
                ),
            )]),
        ));
    }

    let verdicts: Vec<AgeVerdict> = rows
        .iter()
        .map(|row| classify_age(crate::js::js_field(row, "ts"), now, Some(window_ms)))
        .collect();
    let hidden = verdicts.iter().filter(|v| **v == AgeVerdict::Older).count();
    let undated = verdicts
        .iter()
        .filter(|v| **v == AgeVerdict::Undated)
        .count();
    let kept: Vec<JsonValue> = if all {
        rows.to_vec()
    } else {
        rows.iter()
            .zip(&verdicts)
            .filter(|(_, verdict)| **verdict != AgeVerdict::Older)
            .map(|(row, _)| row.clone())
            .collect()
    };

    Ok((
        kept,
        WindowReceipt {
            window_ms,
            applied: !all,
            considered: rows.len(),
            shown: if all { rows.len() } else { rows.len() - hidden },
            hidden,
            undated,
        },
    ))
}

/// The sentence a person reads (`renderHideWindow`). Silence when nothing
/// was cut.
pub fn render_hide_window(window: &WindowReceipt) -> Vec<String> {
    if !window.applied || window.hidden < 1 {
        return Vec::new(); // MUTANT:window-announces-nothing
    }
    let mut lines = vec![
        String::new(),
        format!(
            "{} older entr{} hidden by the {} history window — `--all` shows {}. Nothing was deleted.",
            window.hidden,
            if window.hidden == 1 { "y is" } else { "ies are" },
            human_window(window.window_ms),
            if window.hidden == 1 { "it" } else { "them" },
        ),
    ];
    if window.undated > 0 {
        lines.push(format!(
            "{} entr{} no readable timestamp and {} SHOWN — the window never hides what it cannot date.",
            window.undated,
            if window.undated == 1 { "y carries" } else { "ies carry" },
            if window.undated == 1 { "is" } else { "are" },
        ));
    }
    lines
}

fn human_window(ms: f64) -> String {
    let days = js_round(ms / (24.0 * 60.0 * 60.0 * 1000.0));
    if days >= 1.0 {
        format!("{}-day", js_number_to_string(days))
    } else {
        format!(
            "{}-hour",
            js_number_to_string(js_round(ms / (60.0 * 60.0 * 1000.0)))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

    fn row(ts: &str) -> JsonValue {
        JsonValue::Object(JsonObject::from([("ts", JsonValue::from(ts))]))
    }

    #[test]
    fn boundary_is_strict() {
        // Exactly 30 days old is WITHIN (the comparison is `>`).
        assert_eq!(
            classify_age(
                Some(&JsonValue::from("1970-01-01T00:00:00.000Z")),
                30.0 * DAY,
                None
            ),
            AgeVerdict::Within
        );
        assert_eq!(
            classify_age(
                Some(&JsonValue::from("1970-01-01T00:00:00.000Z")),
                30.0 * DAY + 1.0,
                None
            ),
            AgeVerdict::Older
        );
    }

    #[test]
    fn undated_is_shown_never_hidden() {
        for ts in [
            JsonValue::Null,
            JsonValue::Int(123),
            JsonValue::from(""),
            JsonValue::from("not a date"),
            // Register #24: a zone-less date-time is undated, and undated shows.
            JsonValue::from("2026-08-19T12:00:00"),
        ] {
            assert_eq!(classify_age(Some(&ts), 1e12, None), AgeVerdict::Undated);
        }
        assert_eq!(classify_age(None, 1e12, None), AgeVerdict::Undated);
    }

    #[test]
    fn no_clock_refuses() {
        let err = apply_hide_window(&[], f64::NAN, false, None).unwrap_err();
        assert_eq!(err.code_string(), "history/no-clock");
    }

    #[test]
    fn window_applies_after_selection_and_reports() {
        let now = 100.0 * DAY;
        let rows = vec![
            row("1970-04-10T00:00:00.000Z"), // ~within (day 100 - 100 = 0 age)
            row("1970-01-01T00:00:00.000Z"), // older
            JsonValue::Object(JsonObject::new()), // undated
        ];
        let (kept, receipt) = apply_hide_window(&rows, now, false, None).unwrap();
        assert_eq!(kept.len(), 2); // the older row is cut, the undated row stays
        assert_eq!(receipt.considered, 3);
        assert_eq!(receipt.shown, 2);
        assert_eq!(receipt.hidden, 1);
        assert_eq!(receipt.undated, 1);
        assert!(receipt.applied);
        // --all renders everything but still reports the would-be cut.
        let (all_kept, all_receipt) = apply_hide_window(&rows, now, true, None).unwrap();
        assert_eq!(all_kept.len(), 3);
        assert_eq!(all_receipt.hidden, 1);
        assert!(!all_receipt.applied);
        assert!(render_hide_window(&all_receipt).is_empty());
        let lines = render_hide_window(&receipt);
        assert_eq!(lines.len(), 3); // blank lead, the sentence, the undated note
        assert!(lines[1].contains("1 older entry is hidden"));
        assert!(lines[1].contains("30-day"));
        assert!(lines[2].contains("1 entry carries no readable timestamp"));
    }
}
