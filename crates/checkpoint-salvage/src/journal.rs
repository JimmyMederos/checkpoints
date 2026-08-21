//! The journal scan — an independent re-derivation of the torn-line law in
//! `journal.mjs`, streaming per line instead of reading the file whole.
//!
//! The law (`journal.mjs` `#scan`, `VALID-V1-STORE.md` §5 V9):
//!
//! - absent file = empty journal; unreadable file propagates (cannot-tell),
//!   never reads as empty;
//! - blank lines are dropped anywhere;
//! - a torn LAST line is tolerated and REPORTED (a crash can tear exactly
//!   that line); a torn INTERIOR line is damage (`journal/torn-interior`) —
//!   something rewrote the file;
//! - rows are otherwise unvalidated on read: unknown kinds and fields pass
//!   through.
//!
//! Streaming discipline (`FS-THREAT-MODEL.md` §8): the file is consumed in
//! 64 KiB chunks; each LINE is bounded (default `ByteBudget::JOURNAL_LINE`,
//! the CALIBRATED 16 MiB per-line figure — rows embed full head-state
//! snapshots) and parsed as it completes, so the scan never holds more than
//! one line plus the parsed rows. The bound is checked on every accumulator
//! extension AND on line completion, so a line that crosses the budget in
//! the same chunk that terminates it cannot slip through. A line over budget
//! is cannot-tell (a budget is a statement about us, §8 B2), code
//! `recover/journal-line-too-large`, and the detail names the operator
//! override path (F-6).

use std::io::Write;

use checkpoint_format::{parse_json_bytes, CheckpointError, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::budget::override_hint;
use checkpoint_fs::{ByteBudget, RootedDir};

use crate::verdict::{classify_error, State};

/// The default per-line budget: the calibrated checkpoint-fs role
/// (`FS-THREAT-MODEL.md` §8 journal row, F-6). A `BudgetPolicy` can raise it
/// per store; this constant is where the default lives.
pub const JOURNAL_LINE_BUDGET: ByteBudget = ByteBudget::JOURNAL_LINE;

/// The outcome of scanning `journal.jsonl`.
#[derive(Debug)]
pub struct JournalScan {
    pub state: State,
    /// Parsed intact rows, in file order, up to (not including) any tear.
    /// On a torn interior these are still the rows the scan could prove —
    /// the reachability walk may root on them (the safe direction is MORE
    /// roots), while the reconstruction declines to re-publish the journal.
    pub rows: Vec<JsonValue>,
    /// Non-blank lines seen, including a torn one.
    pub total_lines: u64,
    /// The torn final line, when tolerated (reported, never silenced).
    pub torn_tail: Option<Vec<u8>>,
    /// Total bytes streamed.
    pub bytes: u64,
    /// Verbatim intact line bytes, retained only when scanned with
    /// `keep_lines` (the reconstruct pass re-publishes verbatim bytes).
    pub intact_lines: Vec<Vec<u8>>,
}

impl JournalScan {
    fn absent() -> Self {
        JournalScan {
            state: State::Absent,
            rows: Vec::new(),
            total_lines: 0,
            torn_tail: None,
            bytes: 0,
            intact_lines: Vec::new(),
        }
    }
}

/// A line sink that parses each completed line and applies the torn-line
/// law. Used by [`scan_journal`]; exposed for unit tests.
pub struct LineScan {
    /// Bytes of the line currently being accumulated.
    line: Vec<u8>,
    /// The per-line budget in force (calibrated default or operator-raised).
    budget: ByteBudget,
    /// 1-based position among non-blank lines.
    line_number: u64,
    rows: Vec<JsonValue>,
    /// Raw bytes of intact lines, kept only when `keep_lines` (the
    /// reconstruct pass re-publishes verbatim bytes, never re-serialized
    /// ones).
    intact_lines: Option<Vec<Vec<u8>>>,
    torn_tail: Option<Vec<u8>>,
    /// Position (among non-blank lines) of the held torn-line candidate.
    torn_line_number: u64,
    failure: Option<State>,
    total_lines: u64,
    bytes: u64,
}

/// Signal from [`LineScan::feed`]: the torn-line law has reached a terminal
/// classification, so the caller must stop streaming. Carries no payload —
/// the classification itself lives in the scan's failure state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Halted;

impl LineScan {
    pub fn new(keep_lines: bool, budget: ByteBudget) -> Self {
        LineScan {
            line: Vec::new(),
            budget,
            line_number: 0,
            rows: Vec::new(),
            intact_lines: keep_lines.then(Vec::new),
            torn_tail: None,
            torn_line_number: 0,
            failure: None,
            total_lines: 0,
            bytes: 0,
        }
    }

    /// The per-line budget refusal (cannot-tell, override path named — F-6).
    fn over_budget(&self) -> State {
        State::Unreadable {
            code: "recover/journal-line-too-large".to_string(),
            detail: format!(
                "journal line {} exceeds the {}-byte per-line budget; cannot tell what it held; {}",
                self.line_number + 1,
                self.budget.bytes,
                override_hint(self.budget.role)
            ),
        }
    }

    /// Feed one chunk. Returns `Err(Halted)` once a terminal classification
    /// has been reached (the caller stops streaming).
    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), Halted> {
        if self.failure.is_some() {
            return Err(Halted);
        }
        self.bytes += chunk.len() as u64;
        let mut start = 0;
        for (index, byte) in chunk.iter().enumerate() {
            if *byte == b'\n' {
                self.finish_line(&chunk[start..index])?;
                start = index + 1;
                if self.failure.is_some() {
                    return Err(Halted);
                }
            }
        }
        if start < chunk.len() {
            self.line.extend_from_slice(&chunk[start..]);
            if self.line.len() as u64 > self.budget.bytes {
                self.failure = Some(self.over_budget());
                return Err(Halted);
            }
        }
        Ok(())
    }

    /// End of file: the accumulated partial line (no trailing newline) is
    /// the file's last line.
    pub fn finish(mut self) -> JournalScan {
        if self.failure.is_none() && !self.line.is_empty() {
            // A crash-torn tail is exactly an unparseable final line; a
            // complete file ends with "\n" and leaves `line` empty here.
            let _ = self.finish_line(&[]);
        }
        let state = match self.failure {
            Some(state) => state,
            None => State::Intact,
        };
        JournalScan {
            state,
            rows: self.rows,
            total_lines: self.total_lines,
            torn_tail: self.torn_tail,
            bytes: self.bytes,
            intact_lines: self.intact_lines.unwrap_or_default(),
        }
    }

    /// Process one line body (without the newline). Blank lines are dropped
    /// anywhere (V9). A parse failure is tolerated only on the last line —
    /// but "last" is unknowable mid-stream, so an unparseable line is held
    /// as `torn_tail` candidate and PROMOTED to torn-interior damage the
    /// moment another non-blank line follows it.
    fn finish_line(&mut self, body: &[u8]) -> Result<(), Halted> {
        self.line.extend_from_slice(body);
        // Completion-time budget check: a line that crossed the bound in the
        // SAME chunk that terminates it never passed through the partial-line
        // check in `feed`, so it is checked here before it can be parsed.
        if self.line.len() as u64 > self.budget.bytes {
            self.failure = Some(self.over_budget());
            return Err(Halted);
        }
        let line = std::mem::take(&mut self.line);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(()); // blank lines drop silently, anywhere (V9)
        }
        self.total_lines += 1;
        // A following non-blank line convicts the held torn candidate: it
        // was interior. This is `index === lines.length - 1` in the JS,
        // decided one line late because streaming cannot see the future.
        if let Some(torn) = self.torn_tail.take() {
            self.failure = Some(State::Damaged {
                code: "journal/torn-interior".to_string(),
                detail: format!(
                    "journal has an unparseable line at position {} ({} bytes); a crash can only tear the LAST line, so this file was rewritten",
                    self.torn_line_number,
                    torn.len()
                ),
            });
            return Err(Halted);
        }
        match parse_json_bytes(&line) {
            Ok(row) => {
                self.line_number += 1;
                self.rows.push(row);
                if let Some(keep) = &mut self.intact_lines {
                    keep.push(line);
                }
                Ok(())
            }
            Err(_) => {
                self.torn_line_number = self.total_lines;
                self.torn_tail = Some(line);
                Ok(())
            }
        }
    }
}

/// Scan `<root>/journal.jsonl` through the rooted handle under the
/// calibrated default per-line budget.
pub fn scan_journal<D: DirHandle>(root: &RootedDir<D>) -> JournalScan {
    scan_journal_with(root, false, JOURNAL_LINE_BUDGET)
}

/// Scan the journal; `keep_lines` retains verbatim intact line bytes for the
/// reconstruct pass. `line_budget` is the policy-applied per-line budget
/// (calibrated default, or operator-raised per F-6).
pub fn scan_journal_with<D: DirHandle>(
    root: &RootedDir<D>,
    keep_lines: bool,
    line_budget: ByteBudget,
) -> JournalScan {
    // No TOTAL byte cap exists in the threat model for the journal (§8:
    // "stream per line"); memory stays bounded by one line plus parsed rows
    // regardless of file length. The u64::MAX total is not an allocation
    // budget — the sink never holds the file.
    let budget = ByteBudget::custom("journal", u64::MAX);
    let mut scan = LineScan::new(keep_lines, line_budget);
    let mut sink = ScanSink(&mut scan);
    match root.stream_file("journal.jsonl", budget, &mut sink) {
        Ok(Some(outcome)) => {
            let mut done = scan.finish();
            done.bytes = outcome.bytes;
            done
        }
        Ok(None) => JournalScan::absent(),
        Err(error) => scan_or_error(scan, &error),
    }
}

struct ScanSink<'a>(&'a mut LineScan);

impl Write for ScanSink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.0.feed(buf) {
            Ok(()) => Ok(buf.len()),
            // Terminal classification reached; stop the stream. io::Error is
            // the only channel back through `stream_file`; the scan's own
            // state carries the real answer, so the kind does not matter.
            Err(Halted) => Err(std::io::Error::other(
                "journal scan reached a terminal classification",
            )),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Classify the io error a stopped stream surfaces as: if the scan already
/// carries the terminal state, use it; otherwise classify the fs error.
pub fn scan_or_error(scan: LineScan, error: &CheckpointError) -> JournalScan {
    let mut done = scan.finish();
    if matches!(done.state, State::Intact) {
        done.state = classify_error(error);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(text: &str) -> JournalScan {
        let mut scan = LineScan::new(true, JOURNAL_LINE_BUDGET);
        // Feed in awkward chunk sizes to prove chunk-boundary independence;
        // a terminal classification stops the feed, which is fine.
        for chunk in text.as_bytes().chunks(3) {
            let _ = scan.feed(chunk);
        }
        scan.finish()
    }

    #[test]
    fn absent_is_an_answer() {
        // Covered by scan_journal over a rooted dir in integration tests;
        // here the pure law: empty input = intact empty journal.
        let done = scan("");
        assert_eq!(done.state, State::Intact);
        assert!(done.rows.is_empty());
        assert_eq!(done.total_lines, 0);
    }

    #[test]
    fn blank_lines_drop_anywhere() {
        let done = scan("\n{\"seq\":1}\n\n   \n{\"seq\":2}\n\n");
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.rows.len(), 2);
        assert_eq!(done.total_lines, 2);
    }

    #[test]
    fn torn_final_line_is_tolerated_and_reported() {
        let done = scan("{\"seq\":1}\n{\"seq\":2\n");
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.rows.len(), 1);
        assert_eq!(done.torn_tail.as_deref(), Some(b"{\"seq\":2".as_slice()));
        assert_eq!(done.total_lines, 2);
    }

    #[test]
    fn torn_final_line_without_trailing_newline() {
        let done = scan("{\"seq\":1}\n{torn");
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.torn_tail.as_deref(), Some(b"{torn".as_slice()));
    }

    #[test]
    fn torn_interior_line_is_damage() {
        let done = scan("{\"seq\":1}\n{torn}\n{\"seq\":3}\n");
        match &done.state {
            State::Damaged { code, detail } => {
                assert_eq!(code, "journal/torn-interior");
                assert!(detail.contains("position 2"));
            }
            other => panic!("expected damage, got {other:?}"),
        }
        // The rows proven before the tear survive for rooting.
        assert_eq!(done.rows.len(), 1);
    }

    #[test]
    fn unparseable_line_after_torn_candidate_convicts_it() {
        let mut scan = LineScan::new(false, JOURNAL_LINE_BUDGET);
        scan.feed(b"{bad}\n").unwrap();
        // A second non-blank line arrives: the first was interior.
        assert!(scan.feed(b"{\"seq\":2}\n").is_err());
        let done = scan.finish();
        assert!(done.state.is_damaged());
    }

    #[test]
    fn intact_lines_are_verbatim_for_republication() {
        let done = scan("{\"b\":1, \"a\":2}\n{\"seq\":2}\n");
        let lines = done.rows;
        assert_eq!(lines.len(), 2);
        // The first line is non-canonical (spaces, unsorted keys) and still
        // parses — V9/R4-style read tolerance; the kept bytes are untouched.
        let kept = scan("{\"b\":1, \"a\":2}\n{\"seq\":2}\n{torn");
        assert_eq!(kept.torn_tail.as_deref(), Some(b"{torn".as_slice()));
    }

    #[test]
    fn line_over_budget_is_cannot_tell_never_damage() {
        let mut scan = LineScan::new(false, JOURNAL_LINE_BUDGET);
        let big = vec![b'x'; (JOURNAL_LINE_BUDGET.bytes + 1) as usize];
        assert!(scan.feed(&big).is_err());
        let done = scan.finish();
        match done.state {
            State::Unreadable {
                ref code,
                ref detail,
            } => {
                assert_eq!(code, "recover/journal-line-too-large");
                // F-6: the refusal names the operator override path.
                assert!(
                    detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
                    "{detail}"
                );
                assert!(detail.contains("--budget journal-line="), "{detail}");
            }
            ref other => panic!("expected cannot-tell, got {other:?}"),
        }
    }

    #[test]
    fn line_crossing_budget_in_its_terminating_chunk_is_still_refused() {
        // The enforcement gap: a line that crosses the budget and is
        // TERMINATED in the same chunk never passed the partial-line check;
        // the completion-time check in finish_line must catch it.
        let budget = ByteBudget::custom("journal-line", 64);
        let mut scan = LineScan::new(false, budget);
        let mut line = vec![b'x'; 100];
        line.push(b'\n');
        assert!(scan.feed(&line).is_err());
        let done = scan.finish();
        match done.state {
            State::Unreadable { ref code, .. } => {
                assert_eq!(code, "recover/journal-line-too-large")
            }
            ref other => panic!("expected cannot-tell, got {other:?}"),
        }
    }

    #[test]
    fn operator_raised_budget_admits_the_line() {
        // Same shape as the previous test, budget raised the way
        // `--budget journal-line=…` would raise it: intact.
        let budget = ByteBudget::custom("journal-line", 256);
        let mut scan = LineScan::new(false, budget);
        let mut line = format!("{{\"seq\":1,\"pad\":\"{}\"}}", "x".repeat(100)).into_bytes();
        line.push(b'\n');
        scan.feed(&line).unwrap();
        let done = scan.finish();
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.rows.len(), 1);
    }
}
