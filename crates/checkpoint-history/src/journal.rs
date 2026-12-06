//! `JournalReader` — the read side of `journal.jsonl`.
//!
//! The torn-line law: a crash can tear only the LAST line. A torn final line
//! is tolerated and RETURNED as `torn`; a torn INTERIOR line refuses
//! `journal/torn-interior` (something rewrote the file). An absent file is an
//! empty journal; an unreadable file propagates — never reads as empty.
//!
//! Also here: the undo/redo target algebra, the anti-crutch checks, the
//! rendered history view (limit selection FIRST, then the 30-day hide
//! window — the order is what makes the announced count true), and the
//! `describe_entry`/`human_age` rendering.
//!
//! Rows stay RAW after the scan (`JournalScan.rows: Vec<JsonValue>`) because
//! the malformed-row law requires a non-object row to flow through
//! `collect_roots` and be named; the typed read door is [`JournalRow`], a
//! zero-copy view the algorithms read through.

use std::path::{Path, PathBuf};

use checkpoint_format::parse::js_number_to_string;
use checkpoint_format::{JsonObject, JsonValue};
use checkpoint_fs::ByteBudget;

use crate::error::{refusal, Error};
use crate::js::{
    js_field, js_map_key, js_max, js_round, js_slice_neg_limit_start, js_strict_eq, js_string,
    js_truthy,
};
use crate::store_fs::StoreFs;
use crate::text::parse_iso_ms;
use crate::window::{apply_hide_window, WindowReceipt};

pub const JOURNAL_FILE: &str = "journal.jsonl";

/// The journal's §8 read budget: "stream per line; 16 MiB per line"
/// (CALIBRATED — rows embed full head-state snapshots, so they scale with
/// head count). The role lives in
/// checkpoint-fs (`ByteBudget::JOURNAL_LINE`); this constant is a
/// pure alias kept so the call sites and the exported name do not move. A
/// line past it refuses typed `fs/budget-exceeded` — carrying the
/// override hint — instead of buffering unboundedly.
pub const JOURNAL_LINE_BUDGET: ByteBudget = ByteBudget::JOURNAL_LINE;

/// The journal row `kind`, classified the way the ECMAScript `=== "undo" | "redo" |
/// "command"` comparisons do. `Other` carries any unknown string — a
/// hand-crafted `kind: "x"` is neither a rewind nor a command — and the raw
/// value is always re-read from the row for rendering, so unknown kinds
/// round-trip byte-exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JournalKind {
    /// A store command (`"command"`).
    Command,
    /// An undo (`"undo"`).
    Undo,
    /// A redo (`"redo"`).
    Redo,
    /// Anything else: an unknown string, a non-string, or a missing key.
    Other(String),
}

impl JournalKind {
    /// Classify a row's raw `kind` field.
    pub fn of(raw: Option<&JsonValue>) -> JournalKind {
        match raw.and_then(JsonValue::as_str) {
            Some("command") => JournalKind::Command,
            Some("undo") => JournalKind::Undo,
            Some("redo") => JournalKind::Redo,
            other => JournalKind::Other(other.unwrap_or_default().to_string()),
        }
    }

    /// True for the rewind kinds (`undo` and `redo`).
    pub fn is_rewind(&self) -> bool {
        matches!(self, JournalKind::Undo | JournalKind::Redo)
    }
}

/// A typed read VIEW over one raw journal row.
///
/// The scan keeps rows raw (`JournalScan.rows: Vec<JsonValue>`) on purpose:
/// the `journal-entry-malformed` cannot-tell law requires a NON-object row
/// to flow through `collect_roots` and be named, which a parse-time struct
/// that can only hold objects could not represent. The algorithms therefore
/// read through this zero-copy borrowed view instead. Every field accessor
/// returns the raw `Option<&JsonValue>` so a rendered row copies the stored
/// bytes verbatim — the view classifies, it never rewrites.
#[derive(Debug, Clone, Copy)]
pub struct JournalRow<'a> {
    raw: &'a JsonValue,
}

impl<'a> JournalRow<'a> {
    /// View any parsed row, object or not (`is_object` names the difference).
    pub fn of(raw: &'a JsonValue) -> JournalRow<'a> {
        JournalRow { raw }
    }

    /// The raw row back out (for verbatim copies the view has no accessor for).
    pub fn raw(self) -> &'a JsonValue {
        self.raw
    }

    /// Whether the row is an object at all — the malformed-row law's test.
    pub fn is_object(self) -> bool {
        self.raw.as_object().is_some()
    }

    /// The raw `seq` field (undefined when absent or the row is no object).
    pub fn seq(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "seq")
    }

    /// The raw `ts` field.
    pub fn ts(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "ts")
    }

    /// The raw `command` field.
    pub fn command(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "command")
    }

    /// The raw `summary` field.
    pub fn summary(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "summary")
    }

    /// The raw `inverse` field (the reversibility test reads its truthiness).
    pub fn inverse(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "inverse")
    }

    /// The raw `target_seq` field (the undo/redo algebra reads it).
    pub fn target_seq(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "target_seq")
    }

    /// The raw `kind` bytes, for verbatim re-rendering. The classified read
    /// is [`JournalRow::kind`]; use that one to make a DECISION about the row.
    pub fn kind_raw(self) -> Option<&'a JsonValue> {
        js_field(self.raw, "kind")
    }

    /// The row's `kind`, classified the way the ECMAScript `===` comparisons do.
    pub fn kind(self) -> JournalKind {
        JournalKind::of(self.kind_raw())
    }
}

/// The parse of the log (`#scan`): parsed rows, the intact raw lines (in
/// order), and the torn tail if one was tolerated.
#[derive(Debug, Clone)]
pub struct JournalScan {
    pub rows: Vec<JsonValue>,
    pub intact: Vec<String>,
    pub torn: Option<String>,
    /// The file has bytes after its last newline, even if they parse or are blank.
    pub unterminated_tail: bool,
}

/// The rendered-history result (`history`): the rows to show plus the
/// window's receipt for what it cut.
#[derive(Debug, Clone)]
pub struct HistoryView {
    pub entries: Vec<JsonValue>,
    pub window: WindowReceipt,
}

/// The read side of `CommandJournal`. No append: the read-only nucleus.
/// Reads go through [`StoreFs`]: a symlinked `journal.jsonl` is a typed
/// `fs/type-mismatch` refusal, never followed — it can no longer be
/// swallowed as a torn tail.
pub struct JournalReader {
    fs: StoreFs,
    file: PathBuf,
}

impl JournalReader {
    /// Bind reads to a store root the caller already holds.
    pub fn from_authority(
        authority: &checkpoint_fs::PlatformRootedDir,
        store_root: impl AsRef<Path>,
    ) -> Result<Self, checkpoint_format::CheckpointError> {
        Ok(JournalReader {
            fs: StoreFs::from_authority(authority)?,
            file: store_root.as_ref().join(JOURNAL_FILE),
        })
    }

    pub fn new(store_root: impl AsRef<Path>) -> Self {
        JournalReader {
            fs: StoreFs::open(store_root.as_ref()),
            file: store_root.as_ref().join(JOURNAL_FILE),
        }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Parse the log, tolerating the ONE torn line a crash can leave. The
    /// file streams line-by-line under [`JOURNAL_LINE_BUDGET`] (§8); a line
    /// past the budget refuses `fs/budget-exceeded`.
    pub fn scan(&self) -> Result<JournalScan, Error> {
        let streamed = match self.fs.stream_lines(JOURNAL_FILE, JOURNAL_LINE_BUDGET)? {
            Some(streamed) => streamed,
            None => {
                return Ok(JournalScan {
                    rows: Vec::new(),
                    intact: Vec::new(),
                    torn: None,
                    unterminated_tail: false,
                });
            }
        };
        let mut raw_lines = streamed.lines;
        // The torn-tail law on RAW BYTES (H127): a crash mid-append can cut
        // a row inside a multi-byte character, so the final UNTERMINATED
        // line may not be UTF-8 at all. That line is the torn tail —
        // tolerated and reported (lossily: it is evidence, never a row) —
        // decided before decoding, or the scan would refuse and the heal
        // that removes the tail could never run.
        let mut torn_bytes = None;
        if streamed.unterminated_tail
            && raw_lines
                .last()
                .is_some_and(|line| std::str::from_utf8(line).is_err())
        {
            torn_bytes = raw_lines.pop();
        }
        // Whole-file parity everywhere else: invalid UTF-8 in any
        // terminated line is the refusal, checked before any line is judged
        // torn or intact (all-whitespace lines are ASCII, so a blank line
        // can never hide invalid bytes).
        let mut decoded: Vec<String> = Vec::with_capacity(raw_lines.len());
        for line in &raw_lines {
            decoded.push(String::from_utf8(line.clone()).map_err(|_| {
                refusal(
                    "json/invalid-utf8",
                    "input is not valid UTF-8",
                    JsonObject::new(),
                )
            })?);
        }
        let lines: Vec<&str> = decoded
            .iter()
            .map(String::as_str)
            .filter(|line| !line.trim().is_empty())
            .collect();
        let mut rows = Vec::new();
        let mut intact = Vec::new();
        let mut torn = None;
        if let Some(bytes) = torn_bytes {
            // Every decoded line now precedes the torn one, so an
            // unparseable line among them is an interior tear.
            let tail = String::from_utf8_lossy(&bytes).into_owned();
            for (index, line) in lines.iter().enumerate() {
                match checkpoint_format::parse_json(line) {
                    Ok(row) => {
                        rows.push(row);
                        intact.push((*line).to_string());
                    }
                    Err(parse_error) => {
                        return Err(self.torn_interior(index, lines.len() + 1, parse_error));
                    }
                }
            }
            return Ok(JournalScan {
                rows,
                intact,
                torn: Some(tail),
                unterminated_tail: true,
            });
        }
        for (index, line) in lines.iter().enumerate() {
            match checkpoint_format::parse_json(line) {
                Ok(row) => {
                    rows.push(row);
                    intact.push((*line).to_string());
                }
                Err(parse_error) => {
                    // The torn LAST line is not silenced, it is RETURNED; a
                    // torn INTERIOR line refuses. Neither path reports a
                    // damaged journal as a clean one.
                    if index == lines.len() - 1 {
                        // MUTANT:torn-interior-tolerated
                        torn = Some((*line).to_string());
                        break;
                    }
                    return Err(self.torn_interior(index, lines.len(), parse_error));
                }
            }
        }
        Ok(JournalScan {
            rows,
            intact,
            torn,
            unterminated_tail: streamed.unterminated_tail,
        })
    }

    /// `journal/torn-interior`: an unparseable line that is not the last.
    fn torn_interior(
        &self,
        index: usize,
        total: usize,
        parse_error: checkpoint_format::CheckpointError,
    ) -> Error {
        refusal(
            "journal/torn-interior",
            format!(
                "journal at {} has an unparseable line at position {} of {}; a crash can only tear the LAST line, so this file was rewritten",
                self.file.display(),
                index + 1,
                total
            ),
            JsonObject::from([
                ("file", JsonValue::from(self.file.display().to_string())),
                ("line_number", JsonValue::Int(index as i64 + 1)),
                ("total_lines", JsonValue::Int(total as i64)),
                ("cause", JsonValue::from(parse_error.message)),
            ]),
        )
    }

    /// Every parsed row (`entries`).
    pub fn entries(&self) -> Result<Vec<JsonValue>, Error> {
        Ok(self.scan()?.rows)
    }

    /// The most recent entry, or none (`last`).
    pub fn last(&self) -> Result<Option<JsonValue>, Error> {
        Ok(self.entries()?.into_iter().last())
    }

    /// The entry an `undo` would reverse: the newest reversible command that
    /// has not already been undone.
    pub fn undo_target(&self) -> Result<Option<JsonValue>, Error> {
        let entries = self.entries()?;
        let mut undone: Vec<String> = Vec::new(); // js_map_key set
        for entry in &entries {
            let row = JournalRow::of(entry);
            match row.kind() {
                JournalKind::Undo => {
                    if let Some(target) = row.target_seq().filter(|v| js_truthy(v)) {
                        let key = js_map_key(target)?;
                        if !undone.contains(&key) {
                            undone.push(key);
                        }
                    }
                }
                JournalKind::Redo => {
                    if let Some(target) = row.target_seq().filter(|v| js_truthy(v)) {
                        undone.retain(|k| *k != js_map_key(target).unwrap_or_default());
                    }
                }
                _ => {}
            }
        }
        for entry in entries.iter().rev() {
            let row = JournalRow::of(entry);
            if row.kind() != JournalKind::Command {
                continue;
            }
            let seq_key = match row.seq() {
                Some(seq) => js_map_key(seq)?,
                None => return Ok(Some(entry.clone())), // undefined seq is in no set
            };
            if !undone.contains(&seq_key) {
                return Ok(Some(entry.clone()));
            }
        }
        Ok(None)
    }

    /// The entry a `redo` would re-apply: the most recently undone command
    pub fn redo_target(&self) -> Result<Option<JsonValue>, Error> {
        let entries = self.entries()?;
        let mut undone: Vec<JsonValue> = Vec::new();
        for entry in &entries {
            let row = JournalRow::of(entry);
            match row.kind() {
                JournalKind::Undo => {
                    if let Some(target) = row.target_seq().filter(|v| js_truthy(v)) {
                        undone.push(target.clone());
                    }
                }
                JournalKind::Redo => {
                    if let Some(target) = row.target_seq().filter(|v| js_truthy(v)) {
                        // lastIndexOf + splice(1): remove the LAST equal element.
                        if let Some(at) = undone.iter().rposition(|v| js_strict_eq(v, target)) {
                            undone.remove(at);
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(seq) = undone.last() else {
            return Ok(None);
        };
        if !js_truthy(seq) {
            return Ok(None);
        }
        Ok(entries
            .iter()
            .find(|entry| {
                JournalRow::of(entry)
                    .seq()
                    .is_some_and(|entry_seq| js_strict_eq(entry_seq, seq))
            })
            .cloned())
    }

    /// ANTI-CRUTCH: was the previous journal entry itself an undo?
    /// (`isConsecutiveUndo` — a consecutive undo escalates instead of
    /// stepping further back.)
    pub fn is_consecutive_undo(&self) -> Result<bool, Error> {
        // MUTANT:anticrutch-disabled
        Ok(self
            .last()?
            .as_ref()
            .map(|entry| JournalRow::of(entry).kind())
            == Some(JournalKind::Undo))
    }

    /// ANTI-CRUTCH, the redo half: the real store commands that have run
    /// since the most recent rewind.
    pub fn intervening_commands(&self) -> Result<Vec<JsonValue>, Error> {
        let entries = self.entries()?;
        let mut rewind_at: Option<usize> = None;
        for (index, entry) in entries.iter().enumerate().rev() {
            if JournalRow::of(entry).kind().is_rewind() {
                rewind_at = Some(index);
                break;
            }
        }
        let Some(rewind_at) = rewind_at else {
            return Ok(Vec::new());
        };
        // MUTANT:redo-staleness-blind
        Ok(entries[rewind_at + 1..]
            .iter()
            .filter(|entry| JournalRow::of(entry).kind() == JournalKind::Command)
            .cloned()
            .collect())
    }

    /// THE RENDERED HISTORY: every act, rewinds included (`history`).
    ///
    /// The 30-day hide window runs AFTER the limit selection, never before;
    /// a row the window cannot date is shown, not hidden. `now` is the
    /// injected clock in epoch milliseconds; a non-finite clock refuses
    /// (`history/no-clock`) rather than reading one.
    pub fn history(&self, limit: Option<i64>, all: bool, now: f64) -> Result<HistoryView, Error> {
        let limit = limit.unwrap_or(10);
        let entries = self.entries()?;
        let start = js_slice_neg_limit_start(entries.len(), limit); // MUTANT:journal-hides-rewinds
        let mut selected: Vec<JsonValue> = Vec::new();
        for entry in entries[start..].iter().rev() {
            let viewed = JournalRow::of(entry);
            let mut row = JsonObject::new();
            // The row is {seq, ts, kind, command: ?? null, summary,
            // reversible, rewind} — keys whose value is `undefined` are
            // OMITTED by JSON.stringify downstream, so they are omitted here.
            if let Some(seq) = viewed.seq() {
                row.set("seq", seq.clone());
            }
            if let Some(ts) = viewed.ts() {
                row.set("ts", ts.clone());
            }
            if let Some(kind) = viewed.kind_raw() {
                row.set("kind", kind.clone());
            }
            row.set(
                "command",
                viewed.command().cloned().unwrap_or(JsonValue::Null),
            );
            if let Some(summary) = viewed.summary() {
                row.set("summary", summary.clone());
            }
            row.set(
                "reversible",
                JsonValue::Bool(viewed.inverse().is_some_and(js_truthy)),
            );
            row.set("rewind", JsonValue::Bool(viewed.kind().is_rewind()));
            selected.push(JsonValue::Object(row));
        }
        let (rows, window) = apply_hide_window(&selected, now, all, None)?; // MUTANT:journal-window-filters-before-limit
        Ok(HistoryView {
            entries: rows,
            window,
        })
    }

    /// The picker an escalation hands over: recent commands, newest first
    /// (`picker`). Deliberately NOT windowed: a command missing from it is a
    /// command the operator cannot choose to reverse.
    pub fn picker(&self, limit: Option<i64>) -> Result<Vec<JsonValue>, Error> {
        let limit = limit.unwrap_or(10);
        let entries = self.entries()?;
        let commands: Vec<&JsonValue> = entries
            .iter()
            .filter(|entry| JournalRow::of(entry).kind() == JournalKind::Command)
            .collect();
        let start = js_slice_neg_limit_start(commands.len(), limit);
        let mut rows = Vec::new();
        for entry in commands[start..].iter().rev() {
            let viewed = JournalRow::of(entry);
            // The row is {seq, ts, command, summary, reversible} — note `command`
            // has NO `?? null` here (unlike `history`); a missing key is
            // undefined and omitted downstream.
            let mut row = JsonObject::new();
            if let Some(seq) = viewed.seq() {
                row.set("seq", seq.clone());
            }
            if let Some(ts) = viewed.ts() {
                row.set("ts", ts.clone());
            }
            if let Some(command) = viewed.command() {
                row.set("command", command.clone());
            }
            if let Some(summary) = viewed.summary() {
                row.set("summary", summary.clone());
            }
            row.set(
                "reversible",
                JsonValue::Bool(viewed.inverse().is_some_and(js_truthy)),
            );
            rows.push(JsonValue::Object(row));
        }
        Ok(rows)
    }
}

/// "undo: overwrite of main, 2m ago" — the named form the spec asks for
/// `now` is epoch milliseconds.
///
/// `new Date(entry.ts)` is evaluated with the strict-ISO parser (an
/// unparseable or absent `ts` fails closed): it is NaN, `Math.max(0,
/// NaN)` is NaN, and the age ladder renders `"NaNd"` — the same degradation
/// ECMAScript produces for a row it cannot date.
pub fn describe_entry(entry: Option<&JsonValue>, now_ms: f64) -> String {
    // The guard is `if (!entry)` — falsy, not null-only.
    let Some(entry) = entry.filter(|e| js_truthy(e)) else {
        return "nothing to undo".to_string();
    };
    let viewed = JournalRow::of(entry);
    let at = match viewed.ts() {
        Some(JsonValue::Str(s)) => parse_iso_ms(s).unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    let age_ms = js_max(0.0, now_ms - at);
    let summary = viewed
        .summary()
        .map(js_string)
        .unwrap_or_else(|| "undefined".to_string());
    format!("{summary} ({} ago)", human_age(age_ms))
}

/// The age ladder. `Math.round` semantics (half toward
/// +Infinity, NaN falls through every comparison to the day branch —
/// `"NaNd"`), never a refusal.
pub fn human_age(ms: f64) -> String {
    let seconds = js_round(ms / 1000.0);
    if seconds < 60.0 {
        return format!("{}s", js_number_to_string(seconds));
    }
    let minutes = js_round(seconds / 60.0);
    if minutes < 60.0 {
        return format!("{}m", js_number_to_string(minutes));
    }
    let hours = js_round(minutes / 60.0);
    if hours < 24.0 {
        return format!("{}h", js_number_to_string(hours));
    }
    format!("{}d", js_number_to_string(js_round(hours / 24.0)))
}

/// `assertReversible` — an entry without an `inverse` is declared
/// irreversible rather than silently un-undoable.
pub fn assert_reversible(entry: Option<&JsonValue>) -> Result<JsonValue, Error> {
    let viewed = entry.map(JournalRow::of);
    let reversible = viewed.and_then(JournalRow::inverse).is_some_and(js_truthy);
    if !reversible {
        return Err(refusal(
            "undo/irreversible",
            format!(
                "{} cannot be reversed",
                viewed
                    .and_then(JournalRow::summary)
                    .map(js_string)
                    .unwrap_or_else(|| "that command".to_string())
            ),
            JsonObject::from([
                (
                    "seq",
                    viewed
                        .and_then(JournalRow::seq)
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                ),
                (
                    "command",
                    viewed
                        .and_then(JournalRow::command)
                        .cloned()
                        .unwrap_or(JsonValue::Null),
                ),
            ]),
        ));
    }
    Ok(entry.expect("checked above").clone())
}

#[cfg(test)]
mod pure_tests {
    use super::*;

    #[test]
    fn human_age_ladder() {
        assert_eq!(human_age(0.0), "0s");
        assert_eq!(human_age(59_400.0), "59s"); // 59.4s rounds to 59
        assert_eq!(human_age(60_000.0), "1m");
        assert_eq!(human_age(59.4 * 60_000.0), "59m"); // rounds within the band
        assert_eq!(human_age(3_600_000.0 * 2.0), "2h");
        assert_eq!(human_age(86_400_000.0 * 2.0), "2d");
        // Math.round semantics: -0.5 rounds toward +Infinity → 0s.
        assert_eq!(human_age(-500.0), "0s");
        // NaN falls through every comparison to the day branch.
        assert_eq!(human_age(f64::NAN), "NaNd");
    }

    #[test]
    fn describe_entry_degrades_like_js() {
        let entry = JsonValue::Object(JsonObject::from([
            ("ts", JsonValue::from("1970-01-01T00:00:00.000Z")),
            ("summary", JsonValue::from("overwrite of main")),
        ]));
        assert_eq!(
            describe_entry(Some(&entry), 120_000.0),
            "overwrite of main (2m ago)"
        );
        // A row without a usable ts ages as NaN.
        let undated = JsonValue::Object(JsonObject::from([("summary", JsonValue::from("x"))]));
        assert_eq!(describe_entry(Some(&undated), 0.0), "x (NaNd ago)");
        assert_eq!(describe_entry(None, 0.0), "nothing to undo");
        // Missing summary renders "undefined" — the ECMAScript template literal.
        let bare = JsonValue::Object(JsonObject::from([(
            "ts",
            JsonValue::from("1970-01-01T00:00:00.000Z"),
        )]));
        assert_eq!(describe_entry(Some(&bare), 0.0), "undefined (0s ago)");
    }

    #[test]
    fn assert_reversible_requires_a_truthy_inverse() {
        let entry = JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(3)),
            ("summary", JsonValue::from("overwrite of main")),
            ("inverse", JsonValue::Object(JsonObject::new())),
        ]));
        assert!(assert_reversible(Some(&entry)).is_ok());
        let no_inverse = JsonValue::Object(JsonObject::from([
            ("seq", JsonValue::Int(4)),
            ("summary", JsonValue::from("prove")),
        ]));
        let err = assert_reversible(Some(&no_inverse)).unwrap_err();
        assert_eq!(err.code_string(), "undo/irreversible");
        assert!(err.to_string().contains("prove cannot be reversed"));
    }
}
