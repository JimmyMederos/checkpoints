//! Read-only live-tree size accounting for the `size-report` command.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use checkpoint_format::{ApiNumber, CheckpointError};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::RootedDir;

use crate::ignore::{read_ignore, IgnoreSet, IGNORE_FILE};
use crate::payload::root_identity;
use crate::utf16_code_unit_cmp;
use crate::walk::{walk_tree, Boundary, WalkBudgets, WalkEntryKind};

const SIZE_REPORT_SUGGESTION_REASON: &str =
    "largest directories in this root — exclude only if you do not want them checkpointed";

/// Inputs that affect the shared capture walk used for size accounting.
#[derive(Debug, Clone)]
pub struct SizeReportRequest {
    /// Store directory excluded by the shared capture boundary, when known.
    pub store_root: Option<PathBuf>,
    /// Declared state-lane floors excluded by the shared capture boundary.
    pub floor_paths: Vec<PathBuf>,
    /// Explicit ignore policy, or `None` to read `.secodeignore` from root.
    pub ignore: Option<IgnoreSet>,
    /// JavaScript `Array.prototype.slice(0, limit)` semantics are applied.
    pub limit: f64,
    /// Explicit bounded-walk ceilings.
    pub budgets: WalkBudgets,
}

impl Default for SizeReportRequest {
    fn default() -> Self {
        Self {
            store_root: None,
            floor_paths: Vec::new(),
            ignore: None,
            limit: 10.0,
            budgets: WalkBudgets::default(),
        }
    }
}

/// One selected top-level size category.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeCategory {
    /// `.` for root files, otherwise the first portable path segment.
    pub path: String,
    /// JavaScript-number sum of regular-file sizes in this category.
    pub bytes: ApiNumber,
    /// JavaScript-number count of regular files plus links in this category.
    pub files: ApiNumber,
}

/// Advisory `.secodeignore` candidate derived from a selected category.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeSuggestion {
    /// Top-level category rendered with a trailing slash.
    pub pattern: String,
    /// The category's JavaScript-number byte sum.
    pub bytes: ApiNumber,
    /// The category's JavaScript-number file/link count.
    pub files: ApiNumber,
    /// Frozen explanation that this is advice, not an applied policy.
    pub reason: &'static str,
}

/// Complete read-only live-tree size report.
#[derive(Debug, Clone, PartialEq)]
pub struct SizeReport {
    /// Stable identity of the lexically resolved live root.
    pub root_id: String,
    /// JavaScript-number sum of all walked regular-file sizes.
    pub total_bytes: ApiNumber,
    /// JavaScript-number count of all walked regular files plus links.
    pub total_files: ApiNumber,
    /// Selected top-level categories in frozen report order.
    pub directories: Vec<SizeCategory>,
    /// Advisory ignore candidates derived from `directories`.
    pub suggestions: Vec<SizeSuggestion>,
    /// Always `.secodeignore`.
    pub ignore_file: &'static str,
    /// Always false: reporting never applies a suggestion.
    pub applied: bool,
}

/// Account for the same bounded, boundary-aware live tree used by capture.
pub fn size_report<D: DirHandle + Sync>(
    root_path: &Path,
    root: &RootedDir<D>,
    request: SizeReportRequest,
) -> Result<SizeReport, CheckpointError> {
    let ignore = match request.ignore {
        Some(ignore) => ignore,
        None => read_ignore(root)?,
    };
    let mut boundary = Boundary::new(root_path).with_floor_paths(request.floor_paths);
    if let Some(store_root) = request.store_root {
        boundary = boundary.with_store_root(store_root);
    }
    let walked = walk_tree(root, &boundary, &ignore, request.budgets)?;

    let mut total_bytes = 0.0;
    let mut total_files = 0.0;
    let mut by_top: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    for entry in walked.entries {
        let bytes = match entry.kind {
            WalkEntryKind::File { size, .. } => size as f64,
            WalkEntryKind::Link { .. } => 0.0,
        };
        total_bytes += bytes;
        total_files += 1.0;
        let top = entry.path.split_once('/').map_or(".", |(top, _)| top);
        let row = by_top.entry(top.to_owned()).or_default();
        row.0 += bytes;
        row.1 += 1.0;
    }

    let mut directories: Vec<SizeCategory> = by_top
        .into_iter()
        .map(|(path, (bytes, files))| SizeCategory {
            path,
            bytes: ApiNumber::finite(bytes).expect("finite filesystem byte sum"),
            files: ApiNumber::finite(files).expect("finite filesystem entry count"),
        })
        .collect();
    directories.sort_by(|left, right| {
        right
            .bytes
            .get()
            .partial_cmp(&left.bytes.get())
            .unwrap_or(Ordering::Equal)
            .then_with(|| utf16_code_unit_cmp(&left.path, &right.path))
    });
    directories.truncate(slice_end(directories.len(), request.limit));

    let suggestions = directories
        .iter()
        .filter(|row| row.path != "." && row.bytes.get() > 0.0)
        .map(|row| SizeSuggestion {
            pattern: format!("{}/", row.path),
            bytes: row.bytes,
            files: row.files,
            reason: SIZE_REPORT_SUGGESTION_REASON,
        })
        .collect();

    Ok(SizeReport {
        root_id: root_identity(root_path),
        total_bytes: ApiNumber::finite(total_bytes).expect("finite filesystem byte sum"),
        total_files: ApiNumber::finite(total_files).expect("finite filesystem entry count"),
        directories,
        suggestions,
        ignore_file: IGNORE_FILE,
        applied: false,
    })
}

fn slice_end(len: usize, limit: f64) -> usize {
    if limit.is_nan() || limit == f64::NEG_INFINITY {
        return 0;
    }
    if limit == f64::INFINITY {
        return len;
    }
    let integer = limit.trunc();
    if integer >= 0.0 {
        (integer as usize).min(len)
    } else {
        len.saturating_sub((-integer) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::slice_end;

    #[test]
    fn limit_uses_javascript_slice_end_semantics() {
        assert_eq!(slice_end(4, f64::NAN), 0);
        assert_eq!(slice_end(4, 2.9), 2);
        assert_eq!(slice_end(4, -1.9), 3);
        assert_eq!(slice_end(4, -99.0), 0);
        assert_eq!(slice_end(4, f64::INFINITY), 4);
        assert_eq!(slice_end(4, f64::NEG_INFINITY), 0);
    }
}
