//! The ceremony's measured consequence (Wave 1): delete-set assessment and
//! announcement rendering, ported from `files-restore.mjs:646-795`.
//!
//! THE RULE THAT MAKES ASSESSMENT NOT DECORATION: a check that reports
//! "nothing unusual" when it could not look is worse than no check — it
//! converts ignorance into reassurance. An unenumerable captured-path set
//! yields `cannot_tell`, and cannot_tell escalates exactly like unusual.

/// Frozen JS defaults (`files-restore.mjs:339`).
#[derive(Debug, Clone, Copy)]
pub struct DeleteThresholds {
    pub max_deletes: u64,
    pub max_bytes: u64,
}

pub const DEFAULT_DELETE_THRESHOLDS: DeleteThresholds = DeleteThresholds {
    max_deletes: 100,
    max_bytes: 50 * 1024 * 1024,
};

/// The measured consequence for the delete half of a restore. Every number
/// here comes from RESOLVED lstats (see resolve.rs) — never from plan rows.
#[derive(Debug, Clone, Default)]
pub struct Announcement {
    pub root: String,
    /// (path, size, is_link) rows in plan order; sizes from resolution.
    pub deletes: Vec<(String, u64, bool)>,
}

impl Announcement {
    pub fn count(&self) -> u64 {
        self.deletes.len() as u64
    }

    pub fn total_bytes(&self) -> u64 {
        self.deletes.iter().map(|d| d.1).sum()
    }

    /// Top paths named individually (`TOP_PATHS = 10`).
    pub fn top_paths(&self, limit: usize) -> impl Iterator<Item = &(String, u64, bool)> {
        self.deletes.iter().take(limit)
    }
}

/// The store's answer to "has any checkpoint ever held this path".
#[derive(Debug, Clone)]
pub enum CapturedPaths {
    Enumerated,
    CannotTell { reason: String },
}

/// Nothing unusual / unusual / could-not-look — never "fine" when blind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub unusual: bool,
    pub cannot_tell: bool,
    pub reasons: Vec<(String, String)>,
}

pub fn assess_delete_set(
    announcement: &Announcement,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
) -> Assessment {
    let mut reasons: Vec<(String, String)> = Vec::new();

    if announcement.count() > thresholds.max_deletes {
        reasons.push((
            "count-over-threshold".to_string(),
            format!(
                "{} deletes exceeds the {} threshold",
                announcement.count(),
                thresholds.max_deletes
            ),
        ));
    }
    if announcement.total_bytes() > thresholds.max_bytes {
        reasons.push((
            "bytes-over-threshold".to_string(),
            format!(
                "{} bytes exceeds the {} threshold",
                announcement.total_bytes(),
                thresholds.max_bytes
            ),
        ));
    }

    // MUTANT analog: empty-delete-set-still-escalates.
    if announcement.count() == 0 {
        return Assessment {
            unusual: !reasons.is_empty(),
            cannot_tell: false,
            reasons,
        };
    }

    match captured_paths {
        Some(CapturedPaths::Enumerated) => Assessment {
            unusual: !reasons.is_empty(),
            cannot_tell: false,
            reasons,
        },
        other => {
            let why = format!(
                "cannot determine whether any of these {} path(s) were ever captured: {}",
                announcement.count(),
                match other {
                    Some(CapturedPaths::CannotTell { reason }) => reason.clone(),
                    _ => "the store's captured-path set was not supplied".to_string(),
                }
            );
            reasons.push(("never-captured-unknowable".to_string(), why));
            Assessment {
                unusual: true,
                cannot_tell: true,
                reasons,
            }
        }
    }
}

/// One human sentence per line — §1a heavy-verb style: consequence before
/// consent. Byte-exact where the corpus compares.
pub fn render_announcement(announcement: &Announcement, assessment: &Assessment) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "This restore will DELETE {} file(s), {} bytes, from {}.",
        announcement.count(),
        announcement.total_bytes(),
        announcement.root,
    ));
    for (path, size, is_link) in announcement.top_paths(10) {
        lines.push(format!(
            "  delete {path} ({size} bytes{})",
            if *is_link {
                ", a link — the link only, never its target"
            } else {
                ""
            }
        ));
    }
    let named = announcement.top_paths(10).count() as u64;
    if announcement.count() > named {
        lines.push(format!("  ...and {} more", announcement.count() - named));
    }
    for (code, detail) in &assessment.reasons {
        lines.push(format!("  -- {code}: {detail}"));
    }
    lines
}
