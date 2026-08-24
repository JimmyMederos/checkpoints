//! The ceremony's measured consequence (Wave 1): delete-set assessment and
//! announcement rendering, ported from `files-restore.mjs:646-795`.
//!
//! THE RULE THAT MAKES ASSESSMENT NOT DECORATION: a check that reports
//! "nothing unusual" when it could not look is worse than no check — it
//! converts ignorance into reassurance. An unenumerable captured-path set
//! yields `cannot_tell`, and cannot_tell escalates exactly like unusual.
//! (Wave-1 exit correction: Enumerated CARRIES THE SET — every measured
//! target is compared against it and never-captured paths are returned.)

use std::collections::BTreeSet;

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

/// One measured delete (path relative to root, size from RESOLVED lstat,
/// whether the landing place was a link).
#[derive(Debug, Clone)]
pub struct DeleteRow {
    pub path: String,
    pub size: u64,
    pub is_link: bool,
}

/// One measured overwrite: an in-checkpoint path CHANGED SINCE capture.
/// Overwriting an uncaptured edit is destructive too.
#[derive(Debug, Clone)]
pub struct OverwriteRow {
    pub path: String,
    pub bytes_at_risk: u64,
    pub new_size: u64,
    pub is_link: bool,
}

/// The measured consequence. Every number comes from RESOLVED lstats
/// (see resolve.rs) — never from plan rows.
#[derive(Debug, Clone, Default)]
pub struct Announcement {
    pub root: String,
    pub deletes: Vec<DeleteRow>,
    pub overwrites: Vec<OverwriteRow>,
}

impl Announcement {
    pub fn count(&self) -> u64 {
        self.deletes.len() as u64
    }

    pub fn total_bytes(&self) -> u64 {
        self.deletes.iter().map(|d| d.size).sum()
    }

    pub fn overwrite_count(&self) -> u64 {
        self.overwrites.len() as u64
    }

    pub fn overwrite_bytes(&self) -> u64 {
        self.overwrites.iter().map(|o| o.bytes_at_risk).sum()
    }
}

/// The store's answer to "has any checkpoint ever held this path".
#[derive(Debug, Clone)]
pub enum CapturedPaths {
    /// A REAL answer: every path any checkpoint has ever held.
    Enumerated(BTreeSet<String>),
    CannotTell {
        reason: String,
    },
}

/// Nothing unusual / unusual / could-not-look — never "fine" when blind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub unusual: bool,
    pub cannot_tell: bool,
    pub reasons: Vec<(String, String)>,
    /// Measured targets absent from the enumerated set (empty unless
    /// enumerated AND some deletes were never captured).
    pub never_captured: Vec<String>,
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
            never_captured: vec![],
        };
    }

    match captured_paths {
        Some(CapturedPaths::Enumerated(set)) => {
            // EVERY measured target is compared; absence escalates BY PATH.
            let mut never: Vec<String> = announcement
                .deletes
                .iter()
                .filter(|d| !set.contains(&d.path))
                .map(|d| d.path.clone())
                .collect();
            never.sort();
            let mut unusual = !reasons.is_empty();
            if !never.is_empty() {
                unusual = true;
                reasons.push((
                    "never-captured".to_string(),
                    format!(
                        "{} deleted path(s) appear in no checkpoint: {}",
                        never.len(),
                        never.join(", ")
                    ),
                ));
            }
            Assessment {
                unusual,
                cannot_tell: false,
                reasons,
                never_captured: never,
            }
        }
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
                never_captured: vec![],
            }
        }
    }
}

/// One human sentence per line — §1a heavy-verb style: consequence before
/// consent. The first sentence COMBINES deletes and overwrites when both
/// exist: overwriting an uncaptured edit destroys bytes too, so a delete-
/// only headline would materially understate an ordinary restore.
pub fn render_announcement(announcement: &Announcement, assessment: &Assessment) -> Vec<String> {
    let overwrite_count = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let mut lines = Vec::new();

    if overwrite_count > 0 {
        lines.push(format!(
            "This restore will DESTROY {} file(s), {} bytes, in {}:",
            announcement.count() + overwrite_count,
            announcement.total_bytes() + overwrite_bytes,
            announcement.root,
        ));
        lines.push(format!(
            "  DELETE {} file(s), {} bytes — not in the checkpoint.",
            announcement.count(),
            announcement.total_bytes()
        ));
        lines.push(format!(
            "  OVERWRITE {} file(s), {} bytes — in the checkpoint, and CHANGED SINCE. Their current contents are replaced.",
            overwrite_count, overwrite_bytes
        ));
    } else {
        lines.push(format!(
            "This restore will DELETE {} file(s), {} bytes, from {}.",
            announcement.count(),
            announcement.total_bytes(),
            announcement.root,
        ));
    }
    for d in announcement.deletes.iter().take(10) {
        lines.push(format!(
            "  delete {} ({} bytes{})",
            d.path,
            d.size,
            if d.is_link {
                ", a link — the link only, never its target"
            } else {
                ""
            }
        ));
    }
    let named = announcement.deletes.iter().take(10).count() as u64;
    if announcement.count() > named {
        lines.push(format!("  ...and {} more", announcement.count() - named));
    }
    for o in announcement.overwrites.iter().take(10) {
        lines.push(format!(
            "  overwrite {} ({} bytes lost{}, {} bytes restored)",
            o.path,
            o.bytes_at_risk,
            if o.is_link {
                ", a link replaced by a file"
            } else {
                ""
            },
            o.new_size
        ));
    }
    if overwrite_count > announcement.overwrites.iter().take(10).count() as u64 {
        lines.push(format!(
            "  ...and {} more overwritten",
            overwrite_count - announcement.overwrites.iter().take(10).count() as u64
        ));
    }
    // THE CEREMONY'S PROMINENCE LAW: blindness is shouted, not footnoted.
    if assessment.cannot_tell {
        lines.push("!! CANNOT TELL whether the tree outside the checkpoint survives this — treat as destructive".to_string());
    }
    if assessment.unusual {
        for (code, detail) in &assessment.reasons {
            lines.push(format!("!! UNUSUAL: {code}: {detail}"));
        }
    }
    lines
}
