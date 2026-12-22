//! The ceremony's measured consequence: delete-set assessment and
//! announcement rendering.
//!
//! THE RULE THAT MAKES ASSESSMENT NOT DECORATION: a check that reports
//! "nothing unusual" when it could not look is worse than no check — it
//! converts ignorance into reassurance. An unenumerable captured-path set
//! yields `cannot_tell`, and cannot_tell escalates exactly like unusual.
//!
//! MANIFEST CONTRACT: files-lane entries are
//! `{path, kind:"file", size, hash, mode}` OR `{path, kind:"link", target}`
//! — links carry NO hash and NO size. The typed parser
//! returns Result and refuses malformed entries; an invalid entry must never
//! silently disappear through Option, and never parse as the wrong kind.

use checkpoint_format::JsonValue;
use std::collections::BTreeSet;

/// ECMAScript-compatible defaults.
#[derive(Debug, Clone, Copy)]
pub struct DeleteThresholds {
    pub max_deletes: u64,
    pub max_bytes: u64,
}

pub const DEFAULT_DELETE_THRESHOLDS: DeleteThresholds = DeleteThresholds {
    max_deletes: 100,
    max_bytes: 50 * 1024 * 1024,
};

/// Deleting more than half of the files in the directory is unusual, once it
/// is more than this many: "take me back" in a small project is not.
const LARGE_SHARE_MIN_DELETES: u64 = 10;

/// One measured delete (path relative to root, size from RESOLVED lstat,
/// whether the landing place was a link).
#[derive(Debug, Clone)]
pub struct DeleteRow {
    pub path: String,
    /// The handle-observed landing place from the unlink resolution — the
    /// `targets[].resolved` machine field:
    /// what object was measured.
    pub resolved: std::path::PathBuf,
    pub size: u64,
    pub is_link: bool,
}

/// One measured overwrite: an in-checkpoint FILE whose bytes have diverged
/// — or a link standing where the checkpoint records a file (its own
/// bytes-at-risk is the link's lstat length; the NAME is what is replaced).
#[derive(Debug, Clone)]
pub struct OverwriteRow {
    pub path: String,
    pub bytes_at_risk: u64,
    pub new_size: Option<u64>,
    pub is_link: bool,
}

/// A file whose bytes are the checkpoint's and whose mode is not: the write
/// pass sets the mode and leaves the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeChange {
    pub path: String,
    pub from: u32,
    pub to: u32,
}

/// A typed manifest entry. Links and files are DIFFERENT KINDS, not a flag:
/// a link has a target and no digest; a file has a digest, a size, and an
/// observed mode. Parsing refuses anything else.
#[derive(Debug, Clone, PartialEq)]
pub enum ManifestEntry {
    File {
        path: String,
        digest: String,
        size: u64,
        mode: Option<u32>,
    },
    Link {
        path: String,
        target: String,
    },
}

impl ManifestEntry {
    pub fn path(&self) -> &str {
        match self {
            ManifestEntry::File { path, .. } => path,
            ManifestEntry::Link { path, .. } => path,
        }
    }

    pub fn is_link(&self) -> bool {
        matches!(self, ManifestEntry::Link { .. })
    }

    /// Parse one files-lane payload entry (a capture walk's output).
    /// Malformed entries REFUSE with a typed error; they never vanish into
    /// Option and never parse as the wrong kind.
    pub fn parse(value: &JsonValue) -> Result<ManifestEntry, checkpoint_format::CheckpointError> {
        let refuse = |msg: String| {
            Err(checkpoint_format::error::refusal(
                "restore/manifest-entry-invalid",
                msg,
                checkpoint_format::JsonObject::new(),
            ))
        };
        let Some(o) = value.as_object() else {
            return refuse("manifest entry is not a JSON object".to_string());
        };
        let Some(path) = o.get("path").and_then(JsonValue::as_str) else {
            return refuse("manifest entry has no string path".to_string());
        };
        let Some(kind) = o.get("kind").and_then(JsonValue::as_str) else {
            return refuse(format!("manifest entry {path:?} has no string kind"));
        };
        match kind {
            "file" => {
                let Some(digest) = o.get("hash").and_then(JsonValue::as_str) else {
                    return refuse(format!("manifest file entry {path:?} has no hash"));
                };
                // 64 LOWERCASE hex — anything else is not our capture format.
                let hex_ok = digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                if !hex_ok {
                    return refuse(format!(
                        "manifest file entry {path:?} hash is not 64 lowercase hex digits"
                    ));
                }
                let Some(size_int) = o.get("size").and_then(JsonValue::as_int) else {
                    return refuse(format!("manifest file entry {path:?} has no integer size"));
                };
                if size_int < 0 {
                    return refuse(format!(
                        "manifest file entry {path:?} has negative size {size_int}"
                    ));
                }
                let mode = match o.get("mode") {
                    Some(m) => match m.as_int() {
                        // STRICT: a malformed mode claim
                        // refuses — it never wraps i64 -> u32.
                        Some(v) if (0..=0o7777).contains(&v) => Some(v as u32),
                        _ => {
                            return refuse(format!("manifest file entry {path:?} has invalid mode"))
                        }
                    },
                    None => None,
                };
                Ok(ManifestEntry::File {
                    path: path.to_string(),
                    digest: digest.to_string(),
                    size: size_int as u64,
                    mode,
                })
            }
            "link" => {
                let Some(target) = o.get("target").and_then(JsonValue::as_str) else {
                    return refuse(format!("manifest link entry {path:?} has no string target"));
                };
                Ok(ManifestEntry::Link {
                    path: path.to_string(),
                    target: target.to_string(),
                })
            }
            other => refuse(format!(
                "manifest entry {path:?} has unknown kind {other:?}"
            )),
        }
    }
}

/// How a WRITE target relates to the destination. KEYED ON THE MANIFEST
/// the executor rewrites every link unconditionally,
/// so a manifest LINK is always a relink; a destination symlink where the
/// checkpoint records a FILE is an overwrite of that link, not a relink.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteClass {
    /// Destination absent: nothing at risk.
    FreshCreate,
    /// Dest file matches digest AND size: rewrite harmless, nothing lost.
    Verified,
    /// Manifest entry is a link: the executor rewrites it unconditionally;
    /// no user bytes at risk either way.
    Relink,
    /// Dest exists and differs from the manifest file (diverged file, or a
    /// link standing where a file belongs): bytes_at_risk are destroyed.
    Divergent,
}

/// A classified write row.
#[derive(Debug, Clone)]
pub struct ClassifiedWrite {
    pub path: String,
    pub class: WriteClass,
    pub bytes_at_risk: u64,
    pub new_size: Option<u64>,
    pub is_link: bool,
}

/// A write target standing where the checkpoint records a file, but the
/// destination is a DIRECTORY: refused, never removed.
#[derive(Debug, Clone)]
pub struct BlockedWrite {
    pub path: String,
    pub resolved: std::path::PathBuf,
}

/// Why a manifest write was refused outright.
#[derive(Debug, Clone)]
pub enum RefusalKind {
    /// Resolves outside the restore root.
    OutsideRoot(std::path::PathBuf),
    /// Resolves inside a protected boundary.
    Boundary {
        boundary: String,
        resolved: std::path::PathBuf,
    },
    /// Content uncertainty ONLY: an unreadable regular FILE's bytes could
    /// not be hashed. UNKNOWN IS NEVER "SAME" — it classifies divergent
    /// and WILL be written; the ceremony names the failure.
    ContentUnmeasurableButWritable(checkpoint_format::CheckpointError),
    /// Rooted execution must REFUSE: symlinked parent, invalid path,
    /// forbidden identity, type mismatch. Never written.
    StructuralRefusal(checkpoint_format::CheckpointError),
}

#[derive(Debug, Clone)]
pub struct RefusedWrite {
    pub path: String,
    pub kind: RefusalKind,
}

/// The plan's root-override fact, carried to the loudest renderer line.
#[derive(Debug, Clone)]
pub struct RootOverride {
    pub expected_root_id: String,
    pub actual_root_id: String,
}

/// THE FROZEN ORPHAN-STAGING MATCHER, NOT a substring
/// test: `(?:^|\/)write-[0-9a-f]+-[0-9a-f]{16}\.tmp$` in ANY path segment.
/// A user file named `write-notes.tmp` is the user's, not litter.
pub fn is_orphan_staging(path: &str) -> bool {
    let Some(rest) = path.strip_suffix(".tmp") else {
        return false;
    };
    let segment = rest.rsplit('/').next().unwrap_or(rest);
    let Some(hex_all) = segment.strip_prefix("write-") else {
        return false;
    };
    let Some((id, rand)) = hex_all.split_once('-') else {
        return false;
    };
    let lower_hex = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    !id.is_empty() && lower_hex(id) && rand.len() == 16 && lower_hex(rand)
}

/// The measured consequence. Every number comes from RESOLVED lstats
/// (see resolve.rs) — never from plan rows.
#[derive(Debug, Clone, Default)]
pub struct Announcement {
    pub root: String,
    pub deletes: Vec<DeleteRow>,
    pub overwrites: Vec<OverwriteRow>,
    /// Destinations absent on disk that the write pass will create.
    pub creates: Vec<String>,
    /// Manifest links rewritten unconditionally (counted separately — a
    /// link carries no user bytes, folding it into DESTROY would inflate
    /// the one number that has to be trustworthy).
    pub relinks: Vec<String>,
    /// Files already byte-identical, those in `mode_changes` included.
    pub verified_count: usize,
    pub mode_changes: Vec<ModeChange>,
    /// Directories this restore empties (deepest-first removal order).
    pub emptied_dirs: Vec<String>,
    /// Directories that keep children (named with remaining count).
    pub kept_dirs: Vec<(String, usize)>,
    // --- DELETE-SIDE non-ok rows, TYPED and renderable (never a generic
    // blocked tuple vector the renderer cannot speak) ---
    pub gone_deletes: Vec<String>,
    pub escaped_deletes: Vec<(String, std::path::PathBuf)>,
    pub boundary_escaped_deletes: Vec<(String, String, std::path::PathBuf)>,
    pub directory_collisions: Vec<String>,
    /// Targets observation could not measure THROUGH THE HANDLE — named,
    /// never silently dropped.
    pub cannot_tell_deletes: Vec<(String, checkpoint_format::CheckpointError)>,
    /// Our own killed-write staging leftovers, NAMED AS OURS: excluded from
    /// never-captured escalation but announced.
    pub orphan_staging: Vec<String>,
    /// PLAN-KNOWN boundary facts: distinct from runtime
    /// escapes. protected = delete side refused; inert = manifest side
    /// refused. Both render as their own skipped lines.
    pub protected_by_boundary: Vec<(String, String)>,
    pub inert_by_boundary: Vec<(String, String)>,
    // --- WRITE-side refusals ---
    pub blocked_writes: Vec<BlockedWrite>,
    pub write_refused: Vec<RefusedWrite>,
    pub root_override: Option<RootOverride>,
    /// How many paths are left alone only because the `.ckptignore` in the
    /// directory names them now (a directory is one path).
    pub left_by_current_ignore: usize,
    /// The files it names that are replaced or removed nevertheless, because
    /// the checkpoint has something there: the path and the pattern.
    pub replaces_ignored: Vec<(String, String)>,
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

    /// Files the restore does not touch at all.
    pub fn untouched_count(&self) -> usize {
        self.verified_count.saturating_sub(self.mode_changes.len())
    }

    /// The RESOLVED delete set as plain relative paths.
    pub fn delete_paths(&self) -> Vec<String> {
        self.deletes.iter().map(|d| d.path.clone()).collect()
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
///
/// `--yes` alone covers a delete set that is neither: every path in it is held
/// by the rescue before anything changes (the executor refuses, with nothing
/// changed, if one is not), so a file no checkpoint holds is not lost by
/// deleting it and is not unusual by itself. It is `unusual`, and asks a
/// second time, when it is large (by count, bytes, or share of the directory),
/// when it takes files no checkpoint holds out of a directory the checkpoint
/// was not taken of (a mistyped `--root` looks like that), or when the restore
/// replaces a file that the directory's own `.ckptignore` names.
/// Orphan staging is NOT an assessment reason: naming our own litter must
/// not alone make a restore unusual (oracle law); it renders from the
/// announcement instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub unusual: bool,
    pub cannot_tell: bool,
    pub reasons: Vec<(String, String)>,
    /// Measured targets absent from the enumerated set (empty unless
    /// enumerated AND some deletes were never captured). A fact the plan
    /// states, not by itself a reason.
    pub never_captured: Vec<String>,
}

impl Assessment {
    /// Every reason in words, for a refusal to say.
    pub fn details(&self) -> String {
        let details: Vec<&str> = self.reasons.iter().map(|(_, said)| said.as_str()).collect();
        details.join("; ")
    }
}

pub fn assess_delete_set(
    announcement: &Announcement,
    captured_paths: Option<&CapturedPaths>,
    thresholds: DeleteThresholds,
) -> Assessment {
    let mut reasons: Vec<(String, String)> = Vec::new();

    // LOAD-BEARING CANNOT-TELL: any PROPOSED delete we could
    // not measure through the owned handle makes the whole assessment
    // cannot_tell — the renderer's "will REFUSE" line must be backed by the
    // execution door actually refusing. Checked BEFORE the empty-set early
    // return: zero measured deletes plus unmeasurable ones still escalates.
    if !announcement.cannot_tell_deletes.is_empty() {
        let names: Vec<String> = announcement
            .cannot_tell_deletes
            .iter()
            .map(|(p, _)| p.clone())
            .collect();
        reasons.push((
            "delete-cannot-tell".to_string(),
            format!(
                "{} proposed delete(s) could not be measured through the owned handle: {}",
                names.len(),
                names.join(", ")
            ),
        ));
        return Assessment {
            unusual: true,
            cannot_tell: true,
            reasons,
            never_captured: vec![],
        };
    }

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

    // Every regular file or link there now: deleted, replaced or kept.
    let here = announcement.count()
        + announcement.overwrite_count()
        + announcement.relinks.len() as u64
        + announcement.verified_count as u64;
    if announcement.count() > LARGE_SHARE_MIN_DELETES && announcement.count() * 2 > here {
        reasons.push((
            "share-over-threshold".to_string(),
            format!(
                "{} of the {here} files here would be deleted",
                announcement.count()
            ),
        ));
    }

    // The person told ckpt to keep out of these.
    let named = &announcement.replaces_ignored;
    if !named.is_empty() {
        let shown: Vec<String> = named
            .iter()
            .take(5)
            .map(|(path, pattern)| format!("{path} (\"{pattern}\")"))
            .collect();
        reasons.push((
            "replaces-ignored".to_string(),
            format!(
                "{} file(s) that a save here leaves out would be replaced, after the rescue saves them: {}{}",
                named.len(),
                shown.join(", "),
                if named.len() > shown.len() { ", ..." } else { "" },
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
            // EVERY measured target is compared; absence is named BY PATH.
            // OUR OWN STAGING LITTER IS NOBODY'S WORK — a crash mid-write
            // must not make the NEXT restore louder, so the exact generated
            // shape is excluded (still named via announcement.orphan_staging).
            let mut never: Vec<String> = announcement
                .deletes
                .iter()
                .filter(|d| !set.contains(&d.path) && !is_orphan_staging(&d.path))
                .map(|d| d.path.clone())
                .collect();
            never.sort();
            if !never.is_empty() && announcement.root_override.is_some() {
                reasons.push((
                    "never-captured-elsewhere".to_string(),
                    format!(
                        "{} file(s) no checkpoint holds would be deleted from a directory this checkpoint was not taken of",
                        never.len()
                    ),
                ));
            }
            Assessment {
                unusual: !reasons.is_empty(),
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

fn first_twelve(s: &str) -> String {
    s.chars().take(12).collect()
}

/// The directories a run kept although its announcement said it would remove
/// them (`ExecuteOutcome::kept_dirs`: each with a refusal code, or
/// `protected boundary`), one line each, for the result screen.
pub fn render_kept_by_run(kept: &[(String, String)]) -> Vec<String> {
    kept.iter()
        .map(|(dir, reason)| {
            let why = match reason.as_str() {
                crate::casefold_guard::CODE => format!(
                    "the case rule above it changed during this restore (a directory started \
                     folding names, or another spelling appeared; see {}); remove it by hand \
                     if you want it gone",
                    crate::casefold_guard::TRACKING_ISSUE
                ),
                "protected boundary" => "it is inside a protected boundary".to_string(),
                code => format!("it could not be removed ({code})"),
            };
            format!("kept {dir}/ — not removed: {why}")
        })
        .collect()
}

/// One human sentence per line — §1a heavy-verb style: consequence before
/// consent. Faithful port of renderAnnouncement:
/// EVERY safety-relevant field renders or the model is lying.
pub fn render_announcement(announcement: &Announcement, assessment: &Assessment) -> Vec<String> {
    let overwrite_count = announcement.overwrite_count();
    let overwrite_bytes = announcement.overwrite_bytes();
    let mut lines = Vec::new();

    // BOTH WAYS THIS DESTROYS BYTES, IN ONE SENTENCE, FIRST.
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

    let mut ranked: Vec<&DeleteRow> = announcement.deletes.iter().collect();
    ranked.sort_by(|a, b| b.size.cmp(&a.size).then(a.path.cmp(&b.path)));
    for d in ranked.iter().take(10) {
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
    if announcement.count() > 10 {
        lines.push(format!("  ...and {} more", announcement.count() - 10));
    }
    if !assessment.never_captured.is_empty() {
        lines.push(format!(
            "  {} of these are in no checkpoint yet; the rescue saves them before anything is deleted.",
            assessment.never_captured.len()
        ));
    }

    let mut oranked: Vec<&OverwriteRow> = announcement.overwrites.iter().collect();
    oranked.sort_by(|a, b| {
        b.bytes_at_risk
            .cmp(&a.bytes_at_risk)
            .then(a.path.cmp(&b.path))
    });
    for o in oranked.iter().take(10) {
        let line = match (o.is_link, o.new_size) {
            (false, Some(n)) => format!(
                "  overwrite {} ({} bytes lost, {n} bytes restored)",
                o.path, o.bytes_at_risk
            ),
            (true, Some(n)) => format!(
                "  overwrite {} ({} bytes lost, a link replaced by a file, {n} bytes restored)",
                o.path, o.bytes_at_risk
            ),
            (false, None) => format!(
                "  overwrite {} ({} bytes lost, replaced by a link)",
                o.path, o.bytes_at_risk
            ),
            (true, None) => format!(
                "  overwrite {} ({} bytes lost, a link replaced by a link)",
                o.path, o.bytes_at_risk
            ),
        };
        lines.push(line);
    }
    if overwrite_count > 10 {
        lines.push(format!(
            "  ...and {} more overwritten",
            overwrite_count - 10
        ));
    }

    // NAMED AS OURS: tool litter is announced, never counted beside user work.
    for orphan in &announcement.orphan_staging {
        lines.push(format!(
            "-- {orphan} is a leftover from an interrupted restore (this tool's own staging file), not your work"
        ));
    }

    for row in &announcement.blocked_writes {
        lines.push(format!(
            "!! {} is a DIRECTORY where the checkpoint records a file — this restore will REFUSE rather than remove a tree",
            row.path
        ));
    }
    for row in &announcement.write_refused {
        match &row.kind {
            RefusalKind::OutsideRoot(resolved) => lines.push(format!(
                "!! {} now resolves OUTSIDE the root ({}) and will NOT be written",
                row.path,
                resolved.display()
            )),
            RefusalKind::Boundary { boundary, resolved } => lines.push(format!(
                "!! {} now resolves INSIDE a protected boundary ({}) ({}) and will NOT be written",
                row.path,
                boundary,
                resolved.display()
            )),
            RefusalKind::ContentUnmeasurableButWritable(err) => lines.push(format!(
                "!! {} could not be measured ({}) and is treated as CHANGED — it will be written",
                row.path, err.message
            )),
            RefusalKind::StructuralRefusal(err) => lines.push(format!(
                "!! {} will NOT be written — rooted execution refuses here ({}: {})",
                row.path, err.code, err.message
            )),
        }
    }
    for (path, resolved) in &announcement.escaped_deletes {
        lines.push(format!(
            "!! {path} now resolves OUTSIDE the root ({}) and will be refused",
            resolved.display()
        ));
    }
    for (path, boundary, resolved) in &announcement.boundary_escaped_deletes {
        lines.push(format!(
            "!! {path} now resolves INSIDE a protected boundary ({boundary}: {}) and will be refused",
            resolved.display()
        ));
    }
    for path in &announcement.directory_collisions {
        lines.push(format!(
            "!! {path} is now a DIRECTORY where the delete pass expects a file — refused"
        ));
    }
    for path in &announcement.gone_deletes {
        lines.push(format!("-- {path} is already gone"));
    }
    for (path, err) in &announcement.cannot_tell_deletes {
        lines.push(format!(
            "!! {path} could not be measured ({}) — this restore will REFUSE rather than guess whether to delete it",
            err.message
        ));
    }
    // PROTECTED BOUNDARIES, STATED: plan-time facts are different from
    // runtime discoveries, and both sides are named separately.
    for (path, boundary) in &announcement.protected_by_boundary {
        lines.push(format!(
            "-- skipped: protected boundary — {path} will NOT be deleted ({boundary})"
        ));
    }
    lines.extend(render_inert(&announcement.inert_by_boundary));
    lines.extend(render_left_by_current_ignore(
        announcement.left_by_current_ignore,
    ));

    // THE LOUDEST LINE AMONG THE WARNINGS: restoring outside the captured
    // root sets aside the engine's usual identity guarantee.
    if let Some(ro) = &announcement.root_override {
        lines.push(format!(
            "!! DIFFERENT ROOT: this checkpoint was captured for another directory ({}) and you have accepted restoring it into {} ({}). Nothing here was ever captured by that checkpoint except by coincidence of path.",
            first_twelve(&ro.expected_root_id),
            announcement.root,
            first_twelve(&ro.actual_root_id),
        ));
    }

    // THE CEREMONY'S PROMINENCE LAW: blindness is shouted, not footnoted.
    if assessment.cannot_tell {
        lines.push(
            "!! CANNOT TELL whether these paths were ever captured — this restore will REFUSE rather than guess"
                .to_string(),
        );
    }
    for (_code, detail) in &assessment.reasons {
        lines.push(format!("!! UNUSUAL: {detail}"));
    }

    // THE NON-DESTRUCTIVE REMAINDER, stated last and stated plainly.
    for dir in &announcement.emptied_dirs {
        lines.push(format!(
            "  remove {dir}/ — left empty by these deletes (removed as an empty directory; never as a tree)"
        ));
    }
    for (dir, remaining) in &announcement.kept_dirs {
        lines.push(format!(
            "  keep {dir}/ — {remaining} entr{} not part of this checkpoint remain",
            if *remaining == 1 { "y" } else { "ies" }
        ));
    }
    lines.extend(render_mode_changes(&announcement.mode_changes));
    lines.push(format!(
        "Restoring {} new file(s), {} link(s); {} already match and will not be touched.",
        announcement.creates.len(),
        announcement.relinks.len(),
        announcement.untouched_count(),
    ));
    lines
}

/// What is left alone because no save of the directory keeps it now (none: no
/// line).
pub fn render_left_by_current_ignore(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "-- left alone: {count} path(s) that a save here leaves out (named in .ckptignore, or detected build output) and the checkpoint does not hold; they are not deleted, and not in the rescue"
        )
    })
}

/// How a plan names a boundary that is a linked Git worktree, before its path.
pub const NESTED_WORKTREE: &str = "nested-git-worktree:";

/// The paths a checkpoint holds that a restore leaves alone, with the
/// boundary each is behind: a line per path, or per nested worktree, which
/// may hold thousands.
pub fn render_inert(rows: &[(String, String)]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut worktrees: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (path, reason) in rows {
        match reason.strip_prefix(NESTED_WORKTREE) {
            Some(worktree) => worktrees.entry(worktree).or_default().push(path),
            None => lines.push(format!(
                "-- skipped: protected boundary — {path} is in the checkpoint but will NOT be written ({reason})"
            )),
        }
    }
    for (worktree, paths) in worktrees {
        lines.push(format!(
            "-- left alone: {worktree} is a Git worktree of its own (or its .git cannot be told from one); the {} path(s) this checkpoint holds there are not written: {}{}",
            paths.len(),
            paths[..paths.len().min(3)].join(", "),
            if paths.len() > 3 { ", ..." } else { "" },
        ));
    }
    lines
}

/// The files whose mode alone changes, as a plan announces them (none: no
/// lines).
pub fn render_mode_changes(changes: &[ModeChange]) -> Vec<String> {
    let mut lines = Vec::new();
    if changes.is_empty() {
        return lines;
    }
    lines.push(format!(
        "CHANGE THE MODE of {} file(s) whose content already matches:",
        changes.len()
    ));
    for row in changes.iter().take(10) {
        lines.push(format!(
            "  mode of {}: {:03o} -> {:03o}",
            row.path, row.from, row.to
        ));
    }
    if changes.len() > 10 {
        lines.push(format!("  ...and {} more", changes.len() - 10));
    }
    lines
}

/// The same files on the result screen (`ExecuteOutcome::mode_repaired`).
pub fn render_modes_set(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let shown: Vec<&str> = paths.iter().take(10).map(String::as_str).collect();
    let more = match paths.len() {
        n if n > 10 => format!(" and {} more", n - 10),
        _ => String::new(),
    };
    Some(format!(
        "changed the mode of {} file(s): {}{more}",
        paths.len(),
        shown.join(", ")
    ))
}
