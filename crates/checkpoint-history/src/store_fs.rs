//! `StoreFs` — this crate's one filesystem authority over the store tree
//! (the engine's read path goes through `checkpoint-fs`, like
//! `checkpoint-integrity`'s receipts shim and `checkpoint-salvage`'s scans).
//!
//! Every store-member read resolves component-by-component from the opened
//! root handle with no-follow on every component (FS-THREAT-MODEL C2/C3):
//! a symlinked record file, a symlinked `records/` directory, or a symlinked
//! `journal.jsonl` is a typed `fs/type-mismatch` refusal, never followed out
//! of the root. Reads are bounded by the §8 role budgets (B1: a breach is a
//! typed `fs/budget-exceeded` refusal naming path/role/limit, never silent
//! truncation). Budgets are CALIBRATED per role (checkpoint-fs `budget.rs`)
//! and an operator may RAISE one named role through
//! `CHECKPOINT_RS_BUDGET_OVERRIDES` ([`BudgetPolicy`]); every
//! `fs/budget-exceeded` refusal surfaced here carries the override hint, so
//! a valid-but-oversized historical store names its own way through.
//!
//! Acquisition failure is recorded, not thrown, so each read site keeps its
//! paired behavior: an ABSENT store tree (ENOENT at root open) reads as
//! absent at every member (the ENOENT-is-an-answer law, C8), while any
//! other acquisition failure is the error every site would have raised.
//! Mirrors `checkpoint-integrity/src/receipts.rs`'s `StoreFs`.

use std::io::{self, Write};
use std::path::Path;

use checkpoint_format::CheckpointError;
use checkpoint_fs::budget::{override_hint, BudgetPolicy};
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryMeta, PlatformRootedDir, RootedDir};

/// The crate's one filesystem authority: a `RootedDir` over the store root,
/// plus the open-time error when acquisition failed, plus the operator
/// budget policy (env-derived by default; a MALFORMED override spec is
/// recorded and surfaced at the first budgeted read, never silently
/// ignored).
pub struct StoreFs {
    rooted: Option<PlatformRootedDir>,
    open_error: Option<CheckpointError>,
    policy: BudgetPolicy,
    policy_error: Option<CheckpointError>,
}

/// A budget refusal names its own override path: the operator reading
/// `fs/budget-exceeded` learns exactly how to admit the member. The role
/// comes from the refusal's own detail; the calibrated limit stays in place
/// until the operator raises it.
fn with_override_hint(error: CheckpointError) -> CheckpointError {
    if error.code != "fs/budget-exceeded" {
        return error;
    }
    let role = error
        .detail
        .get("role")
        .and_then(checkpoint_format::JsonValue::as_str)
        .unwrap_or("store-config");
    let hint = override_hint(role);
    let mut detail = error.detail.clone();
    detail.set(
        "override",
        checkpoint_format::JsonValue::from(hint.as_str()),
    );
    CheckpointError::new(
        error.kind,
        error.code,
        format!("{}; {hint}", error.message),
        detail,
    )
}

impl StoreFs {
    /// Bind reads to an already-opened store authority. No ambient pathname
    /// is resolved; all clones retain the same root inode through a larger
    /// decide-check-write transaction.
    pub(crate) fn from_authority(authority: &PlatformRootedDir) -> Result<Self, CheckpointError> {
        let (policy, policy_error) = match BudgetPolicy::from_env() {
            Ok(policy) => (policy, None),
            Err(error) => (BudgetPolicy::new(), Some(error)),
        };
        Ok(StoreFs {
            rooted: Some(authority.try_clone()?),
            open_error: None,
            policy,
            policy_error,
        })
    }
    /// Acquire the store root handle (the one ambient path resolution, per
    /// FS-THREAT-MODEL §4). Never fails: an acquisition error is recorded and
    /// surfaced at each read site instead. The budget policy comes from
    /// `CHECKPOINT_RS_BUDGET_OVERRIDES` (operator override); a malformed
    /// spec is recorded like an acquisition error and surfaces, typed, at the
    /// first budgeted read.
    pub fn open(root: &Path) -> Self {
        let (policy, policy_error) = match BudgetPolicy::from_env() {
            Ok(policy) => (policy, None),
            Err(error) => (BudgetPolicy::new(), Some(error)),
        };
        Self::open_with_policy(root, policy).with_policy_error(policy_error)
    }

    /// Acquire with an EXPLICIT policy (tests, embedders); the environment
    /// is not consulted on this path.
    pub fn open_with_policy(root: &Path, policy: BudgetPolicy) -> Self {
        match RootedDir::open(root) {
            Ok(rooted) => StoreFs {
                rooted: Some(rooted),
                open_error: None,
                policy,
                policy_error: None,
            },
            Err(error) => StoreFs {
                rooted: None,
                open_error: Some(error),
                policy,
                policy_error: None,
            },
        }
    }

    fn with_policy_error(mut self, policy_error: Option<CheckpointError>) -> Self {
        self.policy_error = policy_error;
        self
    }

    /// The recorded policy error, when the env override spec was malformed.
    /// Surfaced lazily at budgeted reads, exactly like `open_error`, so an
    /// unreadable-policy process cannot pretend it read under defaults.
    fn policy_check(&self) -> Result<(), CheckpointError> {
        match &self.policy_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    /// May two names that differ only in case open one entry in the
    /// directory `rel` (case-insensitive APFS, NTFS, ...)? A store that
    /// could not be opened answers yes (fail closed; its reads fail anyway).
    pub fn dir_folds(&self, rel: &str) -> bool {
        match &self.rooted {
            Some(rooted) if rel.is_empty() => rooted.name_semantics().folds_boundaries(),
            Some(rooted) => rooted.dir_name_semantics(rel).folds_boundaries(),
            None => true,
        }
    }

    /// `readdir(rel)`: `Ok(None)` = absent (C8).
    pub fn read_dir(&self, rel: &str) -> Result<Option<Vec<DirEntryInfo>>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.read_dir(rel),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// `readFile(rel)` under the role budget: `Ok(None)` = absent. A
    /// symlinked member is `fs/type-mismatch`; an oversized one is
    /// `fs/budget-exceeded` carrying the operator override hint; both
    /// typed, neither followed nor truncated. The operator policy raises the
    /// passed role budget before the read.
    pub fn read_file(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        self.policy_check()?;
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted
                .read_file_bounded(rel, self.policy.apply(budget))
                .map_err(with_override_hint),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// `lstat(rel)` — the terminal symlink is never followed (C3).
    /// `Ok(None)` = absent.
    pub fn metadata(&self, rel: &str) -> Result<Option<EntryMeta>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.metadata(rel),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// Stream a line-oriented file (the journal): `Ok(None)` = absent.
    ///
    /// The §8 journal budget is PER LINE ("stream per line"; the calibrated
    /// 16 MiB role is `ByteBudget::JOURNAL_LINE`), so the file itself streams
    /// without a whole-file ceiling while the sink enforces the per-line
    /// bound: a line past `line_budget` aborts the stream AT the breach and
    /// refuses typed (`fs/budget-exceeded` with the override hint), never
    /// buffering the hostile line whole. The operator policy raises
    /// `line_budget` before the stream starts.
    pub fn stream_lines(
        &self,
        rel: &str,
        line_budget: ByteBudget,
    ) -> Result<Option<StreamedLines>, CheckpointError> {
        self.policy_check()?;
        let line_budget = self.policy.apply(line_budget);
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => {
                let mut sink = LineSink::new(line_budget.bytes);
                // The whole-file ceiling is deliberately unreachable: the
                // journal's budget is per line, enforced by the sink.
                let file_budget = ByteBudget::custom("journal-file", u64::MAX);
                match rooted.stream_file(rel, file_budget, &mut sink) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Ok(None),
                    Err(err) => {
                        if let Some(over) = sink.over_budget {
                            return Err(with_override_hint(checkpoint_fs::error::budget_exceeded(
                                rel,
                                line_budget.role,
                                over,
                                line_budget.bytes,
                            )));
                        }
                        return Err(err);
                    }
                }
                Ok(Some(sink.finish()))
            }
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(error.clone()),
            (None, None) => unreachable!("open records one or the other"),
        }
    }
}

/// The lines of a streamed file, split as `text.split('\n')` splits them,
/// and whether the last one ended without its newline — the only shape a
/// crash mid-append can leave (the torn-tail law reads it).
#[derive(Debug, Clone, Default)]
pub struct StreamedLines {
    pub lines: Vec<Vec<u8>>,
    pub unterminated_tail: bool,
}

/// The line-splitting sink behind [`StoreFs::stream_lines`]. Completed lines
/// land in `lines`; a line that grows past the budget records the breach and
/// fails the write, which aborts the stream instead of draining a hostile
/// multi-GB line to EOF.
struct LineSink {
    lines: Vec<Vec<u8>>,
    current: Vec<u8>,
    limit: u64,
    over_budget: Option<u64>,
}

impl LineSink {
    fn new(limit: u64) -> Self {
        LineSink {
            lines: Vec::new(),
            current: Vec::new(),
            limit,
            over_budget: None,
        }
    }

    /// Append to the current line; on overflow record the breach and fail.
    fn extend(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.current.extend_from_slice(bytes);
        if self.current.len() as u64 > self.limit {
            self.over_budget = Some(self.current.len() as u64);
            return Err(io::Error::other("line budget exceeded"));
        }
        Ok(())
    }

    /// The split of `text.split('\n')`: a trailing newline ends the last
    /// line, so a final empty segment is not a line; an unterminated tail is.
    fn finish(mut self) -> StreamedLines {
        let unterminated_tail = !self.current.is_empty();
        if unterminated_tail {
            self.lines.push(self.current);
        }
        StreamedLines {
            lines: self.lines,
            unterminated_tail,
        }
    }
}

impl Write for LineSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut rest = buf;
        while let Some(at) = rest.iter().position(|b| *b == b'\n') {
            self.extend(&rest[..at])?;
            self.lines.push(std::mem::take(&mut self.current));
            rest = &rest[at + 1..];
        }
        self.extend(rest)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A read probe on a path that is a DIRECTORY fails EISDIR and the
/// error propagates raw; reproduce that errno where the rooted handle
/// reports a directory (Linux errno 21).
pub(crate) fn eisdir() -> std::io::Error {
    std::io::Error::from_raw_os_error(21)
}

/// Split a member directory path into (containing root, first component):
/// the rooted handle opens at the PARENT so the member directory itself is
/// walked as a no-follow component — a symlinked `records/` or `heads/`
/// directory is then a typed refusal, never followed (repro 2).
pub(crate) fn split_root(dir: &Path) -> (std::path::PathBuf, String) {
    match dir.file_name() {
        Some(name) => {
            let parent = match dir.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => std::path::PathBuf::from("."),
            };
            (parent, name.to_string_lossy().into_owned())
        }
        // No final component (`/`, `..`-terminated): root at the dir itself.
        None => (dir.to_path_buf(), String::new()),
    }
}

/// Join a member path under its directory prefix (`""` prefix = rooted at
/// the directory itself).
pub(crate) fn member_rel(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let path = std::env::temp_dir().join(format!(
                "checkpoint-history-storefs-test-{tag}-{}-{}-{}",
                std::process::id(),
                {
                    // The clock alone is not unique (a coarse Windows timer gives two
                    // parallel tests the same reading); this counter is.
                    static COUNTER: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                },
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            std::fs::create_dir(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            checkpoint_testdir::remove_tree(&self.0).ok();
        }
    }

    /// a member above the calibrated default refuses typed AND the
    /// refusal names the operator override path.
    #[test]
    fn over_calibrated_bound_refuses_naming_the_override() {
        let dir = TempDir::new("over");
        let big = vec![b'x'; (ByteBudget::RECORD.bytes + 1) as usize];
        std::fs::write(dir.0.join("rec.json"), big).unwrap();
        let fs = StoreFs::open_with_policy(&dir.0, BudgetPolicy::new());
        let err = fs
            .read_file("rec.json", ByteBudget::RECORD)
            .expect_err("over the calibrated default must refuse");
        assert_eq!(err.code, "fs/budget-exceeded");
        assert!(
            err.message.contains("CHECKPOINT_RS_BUDGET_OVERRIDES"),
            "{}",
            err.message
        );
        assert!(err.message.contains("'record'"), "{}", err.message);
        assert!(err.detail.get("override").is_some());
    }

    /// the operator-raised named role reads the same member fine; an
    /// override below the default cannot weaken the bound (raise-only).
    #[test]
    fn operator_raised_role_reads_and_raise_only_holds() {
        let dir = TempDir::new("raised");
        let over = (ByteBudget::RECORD.bytes + 1) as usize;
        std::fs::write(dir.0.join("rec.json"), vec![b'x'; over]).unwrap();
        let policy = BudgetPolicy::new().with_override("record", 8 * 1024 * 1024);
        let fs = StoreFs::open_with_policy(&dir.0, policy);
        let bytes = fs
            .read_file("rec.json", ByteBudget::RECORD)
            .unwrap()
            .expect("present");
        assert_eq!(bytes.len(), over);
        // Raise-only: a "lower" override is a no-op — the default still holds.
        let policy = BudgetPolicy::new().with_override("record", 128);
        let fs = StoreFs::open_with_policy(&dir.0, policy);
        assert!(fs.read_file("rec.json", ByteBudget::RECORD).is_err());
    }

    /// A malformed env override spec is a loud typed refusal at the first
    /// budgeted read, never a silently ignored operator instruction.
    #[test]
    fn malformed_policy_is_a_typed_refusal_not_silence() {
        let dir = TempDir::new("policy");
        std::fs::write(dir.0.join("f"), b"x").unwrap();
        let err = BudgetPolicy::parse("records=16MiB").expect_err("typo'd role refuses");
        let fs =
            StoreFs::open_with_policy(&dir.0, BudgetPolicy::new()).with_policy_error(Some(err));
        let err = fs
            .read_file("f", ByteBudget::RECORD)
            .expect_err("malformed policy must surface");
        assert_eq!(err.code, "fs/budget-override-invalid");
    }
}
