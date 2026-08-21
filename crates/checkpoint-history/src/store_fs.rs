//! `StoreFs` — this crate's one filesystem authority over the store tree
//! (F-4: the engine's read path goes through `checkpoint-fs`, like
//! `checkpoint-integrity`'s receipts shim and `checkpoint-salvage`'s scans).
//!
//! Every store-member read resolves component-by-component from the opened
//! root handle with no-follow on every component (FS-THREAT-MODEL C2/C3):
//! a symlinked record file, a symlinked `records/` directory, or a symlinked
//! `journal.jsonl` is a typed `fs/type-mismatch` refusal, never followed out
//! of the root. Reads are bounded by the §8 role budgets (B1: a breach is a
//! typed `fs/budget-exceeded` refusal naming path/role/limit, never silent
//! truncation).
//!
//! Acquisition failure is recorded, not thrown, so each read site keeps its
//! JS-paired behavior: an ABSENT store tree (ENOENT at root open) reads as
//! absent at every member (the JS `ENOENT`-is-an-answer law, C8), while any
//! other acquisition failure is the error every site would have raised.
//! Mirrors `checkpoint-integrity/src/receipts.rs`'s `StoreFs`.

use std::io::{self, Write};
use std::path::Path;

use checkpoint_format::CheckpointError;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryMeta, RootedDir, StdRootedDir};

/// The crate's one filesystem authority: a `RootedDir` over the store root,
/// plus the open-time error when acquisition failed.
pub struct StoreFs {
    rooted: Option<StdRootedDir>,
    open_error: Option<CheckpointError>,
}

fn clone_error(error: &CheckpointError) -> CheckpointError {
    CheckpointError::new(
        error.kind,
        error.code,
        error.message.clone(),
        error.detail.clone(),
    )
}

impl StoreFs {
    /// Acquire the store root handle (the one ambient path resolution, per
    /// FS-THREAT-MODEL §4). Never fails: an acquisition error is recorded and
    /// surfaced at each read site instead.
    pub fn open(root: &Path) -> Self {
        match RootedDir::open(root) {
            Ok(rooted) => StoreFs {
                rooted: Some(rooted),
                open_error: None,
            },
            Err(error) => StoreFs {
                rooted: None,
                open_error: Some(error),
            },
        }
    }

    /// `readdir(rel)`: `Ok(None)` = absent (C8).
    pub fn read_dir(&self, rel: &str) -> Result<Option<Vec<DirEntryInfo>>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.read_dir(rel),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(clone_error(error)),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// `readFile(rel)` under the role budget: `Ok(None)` = absent. A
    /// symlinked member is `fs/type-mismatch`; an oversized one is
    /// `fs/budget-exceeded`; both typed, neither followed nor truncated.
    pub fn read_file(
        &self,
        rel: &str,
        budget: ByteBudget,
    ) -> Result<Option<Vec<u8>>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.read_file_bounded(rel, budget),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(clone_error(error)),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// `lstat(rel)` — the terminal symlink is never followed (C3).
    /// `Ok(None)` = absent.
    pub fn metadata(&self, rel: &str) -> Result<Option<EntryMeta>, CheckpointError> {
        match (&self.rooted, &self.open_error) {
            (Some(rooted), _) => rooted.metadata(rel),
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(clone_error(error)),
            (None, None) => unreachable!("open records one or the other"),
        }
    }

    /// Stream a line-oriented file (the journal): `Ok(None)` = absent.
    ///
    /// The §8 journal budget is PER LINE ("stream per line; 16 MiB per
    /// line", PROPOSED), so the file itself streams without a whole-file
    /// ceiling while the sink enforces the per-line bound: a line past
    /// `line_budget` aborts the stream AT the breach and refuses typed
    /// (`fs/budget-exceeded`), never buffering the hostile line whole.
    /// checkpoint-fs's `budget.rs` carries no journal role (threat-model Q2
    /// gap — reported to the conductor), so the bound is enforced here.
    pub fn stream_lines(
        &self,
        rel: &str,
        line_budget: ByteBudget,
    ) -> Result<Option<Vec<Vec<u8>>>, CheckpointError> {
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
                            return Err(checkpoint_fs::error::budget_exceeded(
                                rel,
                                line_budget.role,
                                over,
                                line_budget.bytes,
                            ));
                        }
                        return Err(err);
                    }
                }
                Ok(Some(sink.finish()))
            }
            (None, Some(error)) if error.code == "ENOENT" => Ok(None),
            (None, Some(error)) => Err(clone_error(error)),
            (None, None) => unreachable!("open records one or the other"),
        }
    }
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
    fn finish(mut self) -> Vec<Vec<u8>> {
        if !self.current.is_empty() {
            self.lines.push(self.current);
        }
        self.lines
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

/// The JS readFile probe on a path that is a DIRECTORY fails EISDIR and the
/// error propagates raw; reproduce that errno where the rooted handle
/// reports a directory (Linux errno 21 — the campaign's evidence platform).
pub(crate) fn eisdir() -> std::io::Error {
    std::io::Error::from_raw_os_error(21)
}

/// Split a member directory path into (containing root, first component):
/// the rooted handle opens at the PARENT so the member directory itself is
/// walked as a no-follow component — a symlinked `records/` or `heads/`
/// directory is then a typed refusal, never followed (F-4 repro 2).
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
