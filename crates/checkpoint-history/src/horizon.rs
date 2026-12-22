//! The 90-day rooting horizon.
//!
//! Two rules: EVERYTHING REACHABLE FROM ANY HEAD IS PERMANENT (heads are
//! enumerated by `collect_roots` before the journal is ever consulted, so a
//! horizon here can only ever decline a JOURNAL root), and UNDO HISTORY
//! RETIRES AT 90 DAYS. The horizon is age PLUS a floor, and the floor wins
//! unconditionally: an entry the product still OFFERS (undo target, redo
//! target, or on the picker's default page) is rooted at any age. The floor
//! is read off the product's own doors, never re-derived.

use std::collections::HashSet;

use checkpoint_format::parse::js_number_to_string;
use checkpoint_format::{JsonObject, JsonValue};

use crate::error::{refusal, Error};
use crate::journal::{JournalReader, JournalRow};
use crate::js::js_round;
use crate::text::parse_iso_ms;

/// 90 days — git's reflog number, deliberately wider than the 30-day
/// history-view hide window (`JOURNAL_HORIZON_MS`). Ruled; deliberately no
/// config key and no env var.
pub const JOURNAL_HORIZON_MS: f64 = 90.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// Why a journal entry roots, or why it does not — the
/// `classifyJournalEntry` verdict. The wire strings are pinned (receipts and
/// tests match them); `as_str` is the serialization boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeptClass {
    /// Rooted because the product still OFFERS this entry — beats age, always.
    Offered,
    /// Rooted because it is inside the horizon.
    Within,
    /// Rooted because it cannot be dated. Ambiguity resolves toward KEEPING.
    Undated,
    /// Declined as a root: retired undo history. A DECISION, never an absence.
    BeyondHorizon,
}

impl KeptClass {
    /// The pinned wire string (`offered` / `within-horizon` / `undated` /
    /// `beyond-horizon`).
    pub fn as_str(self) -> &'static str {
        match self {
            KeptClass::Offered => "offered",
            KeptClass::Within => "within-horizon",
            KeptClass::Undated => "undated",
            KeptClass::BeyondHorizon => "beyond-horizon",
        }
    }
}

/// The seqs the product can still reach, read off the product's own doors:
/// `undoTarget()`, `redoTarget()`, and `picker()` called with NO arguments —
/// the picker's default limit is the limit the escalation refusals actually
/// use.
pub fn offered_seqs(journal: &JournalReader) -> Result<HashSet<i64>, Error> {
    // The whole journal or no answer: undo offers less behind a damaged line,
    // and a collection must not take that for retired history.
    journal.scan()?;
    let mut offered = HashSet::new();
    // `take` only admits ECMAScript integers (safe-range; the parser guarantees it).
    let mut take = |entry: Option<&JsonValue>| {
        if let Some(seq) = entry.and_then(|e| JournalRow::of(e).seq()) {
            if let Some(n) = seq.as_int() {
                offered.insert(n);
            }
        }
    };
    take(journal.undo_target()?.as_ref()); // MUTANT:horizon-floor-drops-the-undo-target
    take(journal.redo_target()?.as_ref()); // MUTANT:horizon-floor-drops-the-redo-target
    for row in journal.picker(None)? {
        take(Some(&row)); // MUTANT:horizon-floor-drops-the-picker
    }
    Ok(offered)
}

/// Why this entry roots, or why it does not.
///
/// THE ORDER OF THESE BRANCHES IS THE SAFETY PROPERTY: the offer floor is
/// tested FIRST, before any arithmetic touches the clock. The boundary is
/// STRICT (`>`): an entry exactly 90 days old is WITHIN and roots. An entry
/// that cannot be dated is KEPT and said so.
pub fn classify_journal_entry(
    entry: Option<&JsonValue>,
    now: f64,
    horizon_ms: Option<f64>,
    offered: &HashSet<i64>,
) -> Result<KeptClass, Error> {
    let horizon_ms = horizon_ms.unwrap_or(JOURNAL_HORIZON_MS);
    if !now.is_finite() {
        return Err(refusal(
            "gc/no-horizon-clock",
            "the rooting horizon needs an injected clock; it does not read one",
            JsonObject::from([(
                "recover",
                JsonValue::from(
                    "pass `now` (epoch milliseconds) — the store injects it from the clock it was opened with",
                ),
            )]),
        ));
    }
    // THE FLOOR, BEFORE THE CLOCK.
    let seq = entry
        .and_then(|e| JournalRow::of(e).seq())
        .and_then(JsonValue::as_int);
    if seq.is_some_and(|seq| offered.contains(&seq)) {
        return Ok(KeptClass::Offered); // MUTANT:horizon-drops-the-offer-floor
    }
    let ts = entry.and_then(|e| JournalRow::of(e).ts());
    match ts {
        // AN ENTRY WE CANNOT DATE IS KEPT AND SAID SO.
        Some(JsonValue::Str(s)) if !s.is_empty() => match parse_iso_ms(s) {
            Some(at) => {
                if now - at > horizon_ms {
                    Ok(KeptClass::BeyondHorizon) // MUTANT:horizon-boundary-unroots-the-edge
                } else {
                    Ok(KeptClass::Within)
                }
            }
            None => Ok(KeptClass::Undated), // MUTANT:horizon-unroots-an-unparseable-ts
        },
        _ => Ok(KeptClass::Undated), // MUTANT:horizon-unroots-what-it-cannot-date
    }
}

/// The predicate `collect_roots` consumes, built ONCE per collection and
/// closed over the offer floor: every entry in a
/// single walk is judged against the SAME floor.
pub struct JournalHorizon {
    now: f64,
    horizon_ms: f64,
    offered: HashSet<i64>,
}

impl JournalHorizon {
    pub fn for_journal(
        journal: &JournalReader,
        now: f64,
        horizon_ms: Option<f64>,
    ) -> Result<Self, Error> {
        let horizon_ms = horizon_ms.unwrap_or(JOURNAL_HORIZON_MS);
        if !now.is_finite() {
            return Err(refusal(
                "gc/no-horizon-clock",
                "the rooting horizon needs an injected clock; it does not read one",
                JsonObject::from([(
                    "recover",
                    JsonValue::from(
                        "pass `now` (epoch milliseconds) — the store injects it from the clock it was opened with",
                    ),
                )]),
            ));
        }
        let offered = offered_seqs(journal)?;
        Ok(JournalHorizon {
            now,
            horizon_ms,
            offered,
        })
    }

    /// The named verdict for one entry.
    pub fn classify(&self, entry: &JsonValue) -> Result<KeptClass, Error> {
        classify_journal_entry(Some(entry), self.now, Some(self.horizon_ms), &self.offered)
    }

    /// The predicate shape `collectRoots` consumes: true = still a root.
    pub fn keeps(&self, entry: &JsonValue) -> Result<bool, Error> {
        Ok(self.classify(entry)? != KeptClass::BeyondHorizon)
    }
}

/// The sentence a person reads when a collection declined to root old
/// history. Silent when the horizon retired
/// nothing — which is every store younger than 90 days.
pub fn render_journal_horizon(journal: &JsonObject) -> Vec<String> {
    let horizoned = journal
        .get("horizoned")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let beyond = journal
        .get("beyond_horizon")
        .and_then(JsonValue::as_int)
        .unwrap_or(0);
    if !horizoned || beyond < 1 {
        return Vec::new(); // MUTANT:horizon-retires-without-announcing
    }
    let horizon_ms = journal
        .get("horizon_ms")
        .and_then(JsonValue::as_int)
        .map(|n| n as f64)
        .unwrap_or(JOURNAL_HORIZON_MS);
    let days = js_round(horizon_ms / (24.0 * 60.0 * 60.0 * 1000.0));
    vec![
        format!(
            "-- {beyond} journal entr{} beyond the {}-day rooting horizon and no longer root anything: undo history that old has retired.",
            if beyond == 1 { "y is" } else { "ies are" },
            js_number_to_string(days),
        ),
        "   Every checkpoint any head still names is kept FOREVER — retiring old undo history never retires a save file.".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

    fn entry(seq: i64, ts: &str) -> JsonValue {
        JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(seq)),
            ("ts", JsonValue::from(ts)),
        ]))
    }

    #[test]
    fn the_floor_is_tested_before_the_clock() {
        let mut offered = HashSet::new();
        offered.insert(7);
        // Ancient but still offered → KEPT, at any age.
        let ancient = entry(7, "1970-01-01T00:00:00.000Z");
        assert_eq!(
            classify_journal_entry(Some(&ancient), 1e13, None, &offered).unwrap(),
            KeptClass::Offered
        );
        // The same age, not offered → declined.
        let old = entry(8, "1970-01-01T00:00:00.000Z");
        assert_eq!(
            classify_journal_entry(Some(&old), 1e13, None, &offered).unwrap(),
            KeptClass::BeyondHorizon
        );
    }

    #[test]
    fn boundary_is_strict_and_undated_keeps() {
        let offered = HashSet::new();
        let at_edge = entry(1, "1970-01-01T00:00:00.000Z");
        // Exactly 90 days old is WITHIN.
        assert_eq!(
            classify_journal_entry(Some(&at_edge), 90.0 * DAY, None, &offered).unwrap(),
            KeptClass::Within
        );
        assert_eq!(
            classify_journal_entry(Some(&at_edge), 90.0 * DAY + 1.0, None, &offered).unwrap(),
            KeptClass::BeyondHorizon
        );
        // Cannot be dated → KEPT, and said so.
        let weird = entry(2, "not a date");
        assert_eq!(
            classify_journal_entry(Some(&weird), 1e13, None, &offered).unwrap(),
            KeptClass::Undated
        );
        let no_ts = JsonValue::Object(JsonObject::from([("seq", JsonValue::Int(3))]));
        assert_eq!(
            classify_journal_entry(Some(&no_ts), 1e13, None, &offered).unwrap(),
            KeptClass::Undated
        );
        // Register #24: a zone-less date-time cannot be dated.
        let zoneless = entry(4, "1970-01-01T00:00:00");
        assert_eq!(
            classify_journal_entry(Some(&zoneless), 1e13, None, &offered).unwrap(),
            KeptClass::Undated
        );
    }

    #[test]
    fn no_clock_refuses() {
        let offered = HashSet::new();
        let e = entry(1, "1970-01-01T00:00:00.000Z");
        let err = classify_journal_entry(Some(&e), f64::NAN, None, &offered).unwrap_err();
        assert_eq!(err.code_string(), "gc/no-horizon-clock");
    }
}
