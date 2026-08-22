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
//! Streaming + retention discipline (`FS-THREAT-MODEL.md` §8, seventh-audit
//! seam 2): the file is consumed in 64 KiB chunks under a TOTAL byte cap
//! (`journal-bytes`, enforced by the stream itself) and each LINE is bounded
//! (`journal-line`). Aggregate bounds close the many-small-rows gap a
//! per-line cap leaves open: row COUNT (`journal-rows` — the scan STOPS the
//! moment the cap crosses), retained parsed-row bytes (`journal-row-bytes`
//! — rows past the cap are counted, not retained, and the truncation is
//! reported), and, for the reconstruction republish pass, the payload
//! buffer (`journal-witness-bytes`). The witness digest (sha256 of exactly
//! the payload bytes: intact lines, newline-terminated) is rolled
//! incrementally while streaming — no line bytes are ever retained for it.
//! A breach of a hard cap is cannot-tell (a budget is a statement about us,
//! §8 B2) with the operator override path named (F-6).

use std::io::Write;

use checkpoint_format::{parse_json_bytes, sha256_hex, CheckpointError, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::budget::{override_hint, BudgetPolicy};
use checkpoint_fs::{ByteBudget, RootedDir};

use crate::verdict::{classify_error, State};

/// The default per-line budget: the calibrated checkpoint-fs role
/// (`FS-THREAT-MODEL.md` §8 journal row, F-6). A `BudgetPolicy` can raise it
/// per store; this constant is where the default lives.
pub const JOURNAL_LINE_BUDGET: ByteBudget = ByteBudget::JOURNAL_LINE;

/// The budget set one journal scan runs under (seventh-audit seam 2). The
/// total stream byte cap (`journal-bytes`) is enforced by the streaming
/// read itself, not held here.
#[derive(Debug, Clone)]
pub struct JournalBudgets {
    /// Per-line cap (`journal-line`).
    pub line: ByteBudget,
    /// Row-count cap (`journal-rows`; its `bytes` carries a COUNT).
    pub rows: ByteBudget,
    /// Retained parsed-row byte cap (`journal-row-bytes`), measured by
    /// source-line bytes — the honest proxy for the parsed `JsonValue`s.
    pub retained: ByteBudget,
    /// Reconstruction republish pass only: intact lines are appended
    /// (newline-terminated) to ONE payload buffer under this cap
    /// (`journal-witness-bytes`). `None` retains nothing.
    pub witness: Option<ByteBudget>,
}

impl JournalBudgets {
    /// The policy-applied budget set; `witness` arms the republish payload
    /// buffer (the reconstruct pass).
    pub fn from_policy(policy: &BudgetPolicy, witness: bool) -> JournalBudgets {
        JournalBudgets {
            line: policy.apply(JOURNAL_LINE_BUDGET),
            rows: policy.apply(ByteBudget::JOURNAL_ROWS),
            retained: policy.apply(ByteBudget::JOURNAL_ROW_BYTES),
            witness: if witness {
                Some(policy.apply(ByteBudget::JOURNAL_WITNESS_BYTES))
            } else {
                None
            },
        }
    }
}

/// The outcome of scanning `journal.jsonl`.
#[derive(Debug)]
pub struct JournalScan {
    pub state: State,
    /// Parsed intact rows, in file order, up to (not including) any tear —
    /// RETAINED under the `journal-row-bytes` cap: rows past the cap are
    /// counted in [`Self::intact_rows`] but not held here.
    /// On a torn interior these are still the rows the scan could prove —
    /// the reachability walk may root on them (the safe direction is MORE
    /// roots), while the reconstruction declines to re-publish the journal.
    pub rows: Vec<JsonValue>,
    /// Every intact row seen, retained or not — the honest total.
    pub intact_rows: u64,
    /// sha256 of exactly the republish payload (intact lines verbatim,
    /// newline-terminated), rolled incrementally: the scan-time witness the
    /// reconstruction plan pins (`JournalPlan::IntactRows`).
    pub witness_digest: String,
    /// Retention stopped at the `journal-row-bytes` cap: `rows` is a PREFIX
    /// of the intact rows. The root walk must not silently root on a subset.
    pub rows_truncated: bool,
    /// Non-blank lines seen, including a torn one.
    pub total_lines: u64,
    /// The torn final line, when tolerated (reported, never silenced).
    pub torn_tail: Option<Vec<u8>>,
    /// Total bytes streamed.
    pub bytes: u64,
    /// The republish payload (intact lines verbatim, newline-terminated),
    /// built only on the reconstruction pass (witness mode) under the
    /// `journal-witness-bytes` cap. Empty otherwise.
    pub payload: Vec<u8>,
}

impl JournalScan {
    fn absent() -> Self {
        JournalScan {
            state: State::Absent,
            rows: Vec::new(),
            intact_rows: 0,
            witness_digest: sha256_hex(b""),
            rows_truncated: false,
            total_lines: 0,
            torn_tail: None,
            bytes: 0,
            payload: Vec::new(),
        }
    }
}

/// A line sink that parses each completed line and applies the torn-line
/// law, under the full [`JournalBudgets`] set. Used by [`scan_journal`];
/// exposed for unit tests.
pub struct LineScan {
    /// Bytes of the line currently being accumulated.
    line: Vec<u8>,
    budgets: JournalBudgets,
    /// 1-based position among non-blank lines.
    line_number: u64,
    rows: Vec<JsonValue>,
    /// Every intact row seen, retained or not.
    intact_rows: u64,
    /// Retained-row byte accounting (source-line bytes proxy).
    retained_bytes: u64,
    rows_truncated: bool,
    /// Rolling sha256 over the payload bytes (intact line + '\n' each).
    witness: sha2::Sha256,
    /// The republish payload, built only in witness mode under its cap.
    payload: Option<Vec<u8>>,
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
    pub fn new(budgets: JournalBudgets) -> Self {
        use sha2::Digest;
        LineScan {
            line: Vec::new(),
            payload: budgets.witness.map(|_| Vec::new()),
            budgets,
            line_number: 0,
            rows: Vec::new(),
            intact_rows: 0,
            retained_bytes: 0,
            rows_truncated: false,
            witness: sha2::Sha256::new(),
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
                self.budgets.line.bytes,
                override_hint(self.budgets.line.role)
            ),
        }
    }

    /// The row-count budget refusal: the scan STOPS the moment the count
    /// crosses (many small valid rows must not defeat the per-line bound).
    fn over_rows(&self) -> State {
        State::Unreadable {
            code: "recover/journal-too-many-rows".to_string(),
            detail: format!(
                "journal holds more than {} rows (the journal-rows budget); cannot tell what the remainder held; {}",
                self.budgets.rows.bytes,
                override_hint(self.budgets.rows.role)
            ),
        }
    }

    /// The republish-payload budget refusal (witness mode only).
    fn over_witness(&self) -> State {
        let budget = self.budgets.witness.expect("witness-mode refusal");
        State::Unreadable {
            code: "recover/journal-witness-too-large".to_string(),
            detail: format!(
                "journal republish payload exceeds the {}-byte journal-witness-bytes budget; cannot re-publish it bounded; {}",
                budget.bytes,
                override_hint(budget.role)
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
            if self.line.len() as u64 > self.budgets.line.bytes {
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
        use sha2::Digest;
        let digest = self.witness.finalize();
        let mut witness_digest = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(witness_digest, "{byte:02x}");
        }
        JournalScan {
            state,
            rows: self.rows,
            intact_rows: self.intact_rows,
            witness_digest,
            rows_truncated: self.rows_truncated,
            total_lines: self.total_lines,
            torn_tail: self.torn_tail,
            bytes: self.bytes,
            payload: self.payload.unwrap_or_default(),
        }
    }

    /// Process one line body (without the newline). Blank lines are dropped
    /// anywhere (V9). A parse failure is tolerated only on the last line —
    /// but "last" is unknowable mid-stream, so an unparseable line is held
    /// as `torn_tail` candidate and PROMOTED to torn-interior damage the
    /// moment another non-blank line follows it.
    fn finish_line(&mut self, body: &[u8]) -> Result<(), Halted> {
        use sha2::Digest;
        self.line.extend_from_slice(body);
        // Completion-time budget check: a line that crossed the bound in the
        // SAME chunk that terminates it never passed through the partial-line
        // check in `feed`, so it is checked here before it can be parsed.
        if self.line.len() as u64 > self.budgets.line.bytes {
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
                self.intact_rows += 1;
                // The row-count cap is a hard stop (seam 2): counting alone
                // must stay bounded against a many-small-rows hostile store.
                if self.intact_rows > self.budgets.rows.bytes {
                    self.failure = Some(self.over_rows());
                    return Err(Halted);
                }
                // The witness digest rolls over exactly the payload bytes
                // (line + '\n'), streamed — nothing retained for it.
                self.witness.update(&line);
                self.witness.update(b"\n");
                // Witness mode (the reconstruct republish pass): build the
                // ONE payload buffer under its cap.
                if let Some(payload) = &mut self.payload {
                    let budget = self.budgets.witness.expect("payload implies cap");
                    if payload.len() as u64 + line.len() as u64 + 1 > budget.bytes {
                        self.failure = Some(self.over_witness());
                        return Err(Halted);
                    }
                    payload.extend_from_slice(&line);
                    payload.push(b'\n');
                }
                // Parsed-row retention: past the cap the row is counted
                // (intact_rows) but NOT retained, and the truncation is
                // reported — never a silent subset.
                if !self.rows_truncated
                    && self.retained_bytes + line.len() as u64 <= self.budgets.retained.bytes
                {
                    self.retained_bytes += line.len() as u64;
                    self.rows.push(row);
                } else {
                    self.rows_truncated = true;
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
/// calibrated default budgets.
pub fn scan_journal<D: DirHandle>(root: &RootedDir<D>) -> JournalScan {
    scan_journal_with(root, &BudgetPolicy::new(), false)
}

/// Scan the journal under `policy` (every `journal-*` role, F-6). `witness`
/// arms the republish payload buffer — the reconstruct pass, which needs the
/// verbatim bytes to re-publish after the count+digest witness verifies.
pub fn scan_journal_with<D: DirHandle>(
    root: &RootedDir<D>,
    policy: &BudgetPolicy,
    witness: bool,
) -> JournalScan {
    // The TOTAL byte cap (`journal-bytes`, seam 2) rides the stream itself:
    // a breach is the fs layer's typed `fs/budget-exceeded` refusal naming
    // the role, classified cannot-tell below. No scan ever holds more than
    // one line plus the bounded retentions.
    let budget = policy.apply(ByteBudget::JOURNAL_BYTES);
    let mut scan = LineScan::new(JournalBudgets::from_policy(policy, witness));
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

    /// Effectively-unbounded aggregate caps, so the torn-line law tests
    /// exercise only the per-line budget unless a test says otherwise.
    fn budgets() -> JournalBudgets {
        JournalBudgets {
            line: JOURNAL_LINE_BUDGET,
            rows: ByteBudget::custom("journal-rows", u64::MAX),
            retained: ByteBudget::custom("journal-row-bytes", u64::MAX),
            witness: None,
        }
    }

    fn scan(text: &str) -> JournalScan {
        scan_with(text, budgets())
    }

    fn scan_with(text: &str, budgets: JournalBudgets) -> JournalScan {
        let mut scan = LineScan::new(budgets);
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
        assert_eq!(done.intact_rows, 0);
        assert_eq!(done.total_lines, 0);
        assert_eq!(done.witness_digest, sha256_hex(b""));
    }

    #[test]
    fn blank_lines_drop_anywhere() {
        let done = scan("\n{\"seq\":1}\n\n   \n{\"seq\":2}\n\n");
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.rows.len(), 2);
        assert_eq!(done.intact_rows, 2);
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
        let mut scan = LineScan::new(budgets());
        scan.feed(b"{bad}\n").unwrap();
        // A second non-blank line arrives: the first was interior.
        assert!(scan.feed(b"{\"seq\":2}\n").is_err());
        let done = scan.finish();
        assert!(done.state.is_damaged());
    }

    #[test]
    fn witness_digest_is_the_payload_sha256_rolled_while_streaming() {
        // Non-canonical bytes (spaces, unsorted keys) still parse — V9/R4
        // read tolerance — and the digest covers the VERBATIM payload.
        let text = "{\"b\":1, \"a\":2}\n{\"seq\":2}\n";
        let done = scan(text);
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.witness_digest, sha256_hex(text.as_bytes()));
        // A tolerated torn tail contributes nothing to the digest.
        let torn = scan("{\"b\":1, \"a\":2}\n{\"seq\":2}\n{torn");
        assert_eq!(torn.torn_tail.as_deref(), Some(b"{torn".as_slice()));
        assert_eq!(torn.witness_digest, done.witness_digest);
        // Order and content sensitivity.
        let swapped = scan("{\"seq\":2}\n{\"b\":1, \"a\":2}\n");
        assert_ne!(swapped.witness_digest, done.witness_digest);
    }

    #[test]
    fn witness_mode_builds_the_payload_under_its_cap() {
        let text = "{\"seq\":1}\n{\"seq\":2}\n";
        let payload_bytes = text.len() as u64;
        // Below the cap: typed cannot-tell, nothing publishable.
        let under = scan_with(
            text,
            JournalBudgets {
                witness: Some(ByteBudget::custom(
                    "journal-witness-bytes",
                    payload_bytes - 1,
                )),
                ..budgets()
            },
        );
        match &under.state {
            State::Unreadable { code, detail } => {
                assert_eq!(code, "recover/journal-witness-too-large");
                assert!(
                    detail.contains("--budget journal-witness-bytes="),
                    "{detail}"
                );
            }
            other => panic!("expected cannot-tell, got {other:?}"),
        }
        // At and above the cap: the exact payload, intact.
        for cap in [payload_bytes, payload_bytes + 64] {
            let done = scan_with(
                text,
                JournalBudgets {
                    witness: Some(ByteBudget::custom("journal-witness-bytes", cap)),
                    ..budgets()
                },
            );
            assert_eq!(done.state, State::Intact, "cap {cap}");
            assert_eq!(done.payload, text.as_bytes());
        }
    }

    #[test]
    fn row_count_cap_stops_the_scan_at_the_crossing() {
        let text = "{\"seq\":1}\n{\"seq\":2}\n{\"seq\":3}\n";
        // Over: the third row crosses a 2-row cap — typed cannot-tell naming
        // the role and the operator override path.
        let over = scan_with(
            text,
            JournalBudgets {
                rows: ByteBudget::custom("journal-rows", 2),
                ..budgets()
            },
        );
        match &over.state {
            State::Unreadable { code, detail } => {
                assert_eq!(code, "recover/journal-too-many-rows");
                assert!(detail.contains("journal-rows"), "{detail}");
                assert!(
                    detail.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
                    "{detail}"
                );
            }
            other => panic!("expected cannot-tell, got {other:?}"),
        }
        // At the cap and below: intact, the count honest.
        for cap in [3, 4] {
            let done = scan_with(
                text,
                JournalBudgets {
                    rows: ByteBudget::custom("journal-rows", cap),
                    ..budgets()
                },
            );
            assert_eq!(done.state, State::Intact, "cap {cap}");
            assert_eq!(done.intact_rows, 3);
        }
    }

    #[test]
    fn retained_row_cap_counts_but_does_not_retain() {
        // Three 10-byte rows; the cap admits exactly the first.
        let text = "{\"seq\":1}\n{\"seq\":2}\n{\"seq\":3}\n";
        let row_len = "{\"seq\":1}".len() as u64;
        let done = scan_with(
            text,
            JournalBudgets {
                retained: ByteBudget::custom("journal-row-bytes", row_len),
                ..budgets()
            },
        );
        // Truncation is NOT a scan failure — but it is never silent.
        assert_eq!(done.state, State::Intact);
        assert!(done.rows_truncated);
        assert_eq!(done.rows.len(), 1, "only the covered row is retained");
        assert_eq!(done.intact_rows, 3, "the count stays honest");
        // The witness digest is unaffected by retention capping.
        assert_eq!(done.witness_digest, sha256_hex(text.as_bytes()));
        // Full coverage: all three retained, no flag.
        let full = scan_with(
            text,
            JournalBudgets {
                retained: ByteBudget::custom("journal-row-bytes", 3 * row_len),
                ..budgets()
            },
        );
        assert!(!full.rows_truncated);
        assert_eq!(full.rows.len(), 3);
    }

    #[test]
    fn line_over_budget_is_cannot_tell_never_damage() {
        let mut scan = LineScan::new(budgets());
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
        // The enforcement gap: a line that crosses the bound and is
        // TERMINATED in the same chunk never passed the partial-line check;
        // the completion-time check in finish_line must catch it.
        let budget = ByteBudget::custom("journal-line", 64);
        let mut scan = LineScan::new(JournalBudgets {
            line: budget,
            ..budgets()
        });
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
        let mut scan = LineScan::new(JournalBudgets {
            line: budget,
            ..budgets()
        });
        let mut line = format!("{{\"seq\":1,\"pad\":\"{}\"}}", "x".repeat(100)).into_bytes();
        line.push(b'\n');
        scan.feed(&line).unwrap();
        let done = scan.finish();
        assert_eq!(done.state, State::Intact);
        assert_eq!(done.rows.len(), 1);
    }
}
