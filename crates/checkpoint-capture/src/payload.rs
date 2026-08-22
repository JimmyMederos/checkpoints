//! Payload envelope assembly — port of `captureFiles`
//! (`packages/checkpoint-engine/src/files-lane.mjs:441-517`), producing a
//! [`JsonValue`] in checkpoint-format's value model plus STRUCTURED notices
//! for the CLI to render.
//!
//! Envelope shape (key order mirrors JS; canonicalization sorts keys anyway):
//! `{root_id, captured_at, ignore:{source,patterns}, scope?, entries,
//! skipped}` where:
//! - `scope` is OMITTED ENTIRELY when the capture was whole-root (`:504-508`)
//!   so an unscoped manifest is byte-identical to pre-scope manifests;
//! - entries carry `{path, kind:"file", size, hash}` (+ `mode` ONLY when the
//!   platform observed one, `:486-487`) or `{path, kind:"link", target}`;
//! - `mode` NEVER enters any digest and there is NO mtime anywhere;
//! - content flows to the caller's publisher through [`CaptureSink`] in ONE
//!   pass per file — nothing buffers whole captures in memory here.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::backend::DirHandle;
use checkpoint_fs::RootedDir;
use sha2::Digest;

use crate::ignore::{read_ignore, IgnoreSet};
use crate::stable_read::{read_for_capture, RaceProbe, MAX_CAPTURE_FILE_BYTES};
use crate::utf16_code_unit_cmp;
use crate::walk::{walk_tree, Boundary, WalkBudgets, WalkEntryKind};

/// The publisher seam: content reaches the caller's store in ONE pass.
/// Called exactly once per captured file with that file's COMPLETE bytes,
/// returning the content address (sha256 hex) it published.
pub trait CaptureSink {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError>;
}

/// A memory-buffering sink for tests and tiny tools: every blob lands in a
/// map keyed by its sha256 hex (the JS default when no store is supplied,
/// `files-lane.mjs:481`).
#[derive(Debug, Default)]
pub struct MemorySink {
    pub blobs: BTreeMap<String, Vec<u8>>,
}

impl CaptureSink for MemorySink {
    fn blob(&mut self, bytes: &[u8]) -> Result<String, CheckpointError> {
        let mut hasher = sha2::Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let hash: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        self.blobs.insert(hash.clone(), bytes.to_vec());
        Ok(hash)
    }
}

/// A stable identity for a root, so restore can refuse a different one —
/// the exact `rootIdentity` port (`files-lane.mjs:585-587`): first 32 hex
/// chars of sha256 over the LEXICALLY resolved path, lowercased. Never
/// touches the filesystem (JS `path.resolve` doesn't either).
pub fn root_identity(root_path: &Path) -> String {
    let resolved = crate::walk::lexical_resolve(root_path);
    let lowered = resolved.to_string_lossy().to_lowercase();
    let mut hasher = sha2::Sha256::new();
    hasher.update(lowered.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..32].to_string()
}

/// ISO-8601 UTC with millisecond precision — the shape JS `Date#toISOString`
/// produces (`2026-08-22T12:34:56.789Z`). Hand-rolled civil-from-days date
/// math keeps the lane dependency-free.
pub fn iso8601_utc(t: SystemTime) -> String {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = secs.div_euclid(86_400);
    let second_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60,
    );
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 → (y, m, d).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// Normalize the caller's scope selectors, refusing rather than narrowing to
/// nothing — the exact `normalizeScopeSelectors` port
/// (`files-lane.mjs:979-998`). `None` = whole root. A blank selector stays
/// `""`, which [`in_selection`] reads as "the whole root" (the honest
/// reading of `take <ref> -- .`) — quirk preserved deliberately.
pub fn normalize_scope_selectors(
    scope: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, CheckpointError> {
    let Some(raw) = scope else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(refusal(
            "files/empty-scope",
            "a capture scope with no paths would capture nothing; omit the scope to \
             capture the whole root",
            JsonObject::new(),
        ));
    }
    let mut selectors = Vec::with_capacity(raw.len());
    for value in raw {
        let trimmed = value.trim().to_string();
        // Accept what a shell hands over — `./AGENTS.md`, backslash paths —
        // and store the one POSIX spelling selection compares against.
        let mut normalized = trimmed.replace('\\', "/");
        if let Some(stripped) = normalized.strip_prefix("./") {
            normalized = stripped.to_string();
        }
        while normalized.ends_with('/') {
            normalized.pop();
        }
        if normalized.is_empty() && !trimmed.is_empty() {
            return Err(refusal(
                "files/bad-scope",
                "a capture scope path must name something",
                JsonObject::from([("value", JsonValue::from(value))]),
            ));
        }
        if normalized.starts_with('/') || normalized.split('/').any(|c| c == "..") {
            return Err(refusal(
                "files/scope-escapes-root",
                "a capture scope path must be relative and must not climb out of the root",
                JsonObject::from([("value", JsonValue::from(value))]),
            ));
        }
        selectors.push(normalized);
    }
    Ok(Some(selectors))
}

/// Does this manifest-shaped path fall inside one of the selectors? NEVER a
/// substring test — `src/app` must not match `src/apple.txt` (`inSelection`,
/// `files-lane.mjs:1000-1007`).
pub fn in_selection(selectors: &[String], rel_path: &str) -> bool {
    selectors.iter().any(|selector| {
        selector.is_empty() || rel_path == selector || rel_path.starts_with(&format!("{selector}/"))
    })
}

/// One structured row of a notice: WHAT was skipped, by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeRow {
    pub path: String,
    pub kind: String,
}

/// A structured notice for the CLI to render. The library returns DATA, not
/// sentences (`captureNotices` doctrine, `files-lane.mjs:256-279`): the
/// count in whatever message the CLI prints and the rows it lists cannot
/// disagree because both come from here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub code: &'static str,
    pub level: &'static str,
    pub total_skipped: usize,
    /// At most 8 rows shown; `total_skipped` carries the real count so the
    /// CLI can say "and N more".
    pub rows: Vec<NoticeRow>,
}

/// The capture's own notices, derived from what the walk could not claim.
/// Empty exactly when nothing was skipped (`files-lane.mjs:265-279`).
pub fn capture_notices(skipped: &[crate::walk::SkippedRow]) -> Vec<Notice> {
    if skipped.is_empty() {
        return Vec::new();
    }
    Vec::new()
        .into_iter()
        .chain(Some(Notice {
            code: "files/special-files-skipped",
            level: "loud",
            total_skipped: skipped.len(),
            rows: skipped
                .iter()
                .take(8)
                .map(|row| NoticeRow {
                    path: row.path.clone(),
                    kind: row.kind.clone(),
                })
                .collect(),
        }))
        .collect()
}

/// Everything a capture needs besides the rooted authority itself.
pub struct CaptureRequest {
    /// Another tool's store location, if one exists near/inside the root
    /// (boundary name `"checkpoint-store"`).
    pub store_root: Option<std::path::PathBuf>,
    /// Declared state-lane floor paths inside the root (boundary name
    /// `"state-lane-floor"`). DECLARED, never discovered.
    pub floor_paths: Vec<std::path::PathBuf>,
    /// An explicit ignore set; `None` reads `.secodeignore` at the root.
    pub ignore: Option<IgnoreSet>,
    /// Caller scope selectors; `None` = whole root (payload omits `scope`).
    pub scope_selectors: Option<Vec<String>>,
    /// Override for `root_id`; computed from the resolved path when absent.
    pub root_id: Option<String>,
    /// Per-file ceiling; production never lowers the shipped law.
    pub max_file_bytes: u64,
    /// Explicit walk budgets (conductor correction).
    pub budgets: WalkBudgets,
    /// Override for `captured_at`; wall clock when absent.
    pub captured_at: Option<String>,
}

impl Default for CaptureRequest {
    fn default() -> Self {
        CaptureRequest {
            store_root: None,
            floor_paths: Vec::new(),
            ignore: None,
            scope_selectors: None,
            root_id: None,
            max_file_bytes: MAX_CAPTURE_FILE_BYTES,
            budgets: WalkBudgets::default(),
            captured_at: None,
        }
    }
}

/// The capture result: the FILES payload envelope plus structured notices.
#[derive(Debug, Clone)]
pub struct CaptureOutcome {
    pub payload: JsonValue,
    pub notices: Vec<Notice>,
}

/// Capture a tree into a FILES payload. Every recorded file passed the
/// stability protocol ([`read_for_capture`]); every blob went to `sink`
/// exactly once; the envelope is assembled as data for the STORE lane to
/// publish.
///
/// Out-of-scope is NOT `skipped` (`files-lane.mjs:466-471`): the walk runs
/// whole (so boundaries stay enforced and budgets bounded), then selection
/// narrows what gets READ.
pub fn capture_files<D, S, P>(
    root_path: &Path,
    root: &RootedDir<D>,
    request: CaptureRequest,
    sink: &mut S,
    probe: &P,
) -> Result<CaptureOutcome, CheckpointError>
where
    D: DirHandle,
    S: CaptureSink,
    P: RaceProbe,
{
    // NOT the machine's current ignore set — the one in force at capture.
    let ignore = match &request.ignore {
        Some(explicit) => explicit.clone(),
        None => read_ignore(root)?,
    };
    let boundary = match &request.store_root {
        Some(store_root) => Boundary::new(root_path)
            .with_store_root(store_root.clone())
            .with_floor_paths(request.floor_paths.clone()),
        None => Boundary::new(root_path).with_floor_paths(request.floor_paths.clone()),
    };

    let walked_all = walk_tree(root, &boundary, &ignore, request.budgets)?;
    let selectors = normalize_scope_selectors(request.scope_selectors)?;
    // Out-of-scope paths are filtered BEFORE reading (`files-lane.mjs:471`);
    // the scope itself is the record and goes into the manifest below.
    let selected: Vec<&crate::walk::WalkedEntry> = match &selectors {
        None => walked_all.entries.iter().collect(),
        Some(selectors) => walked_all
            .entries
            .iter()
            .filter(|entry| in_selection(selectors, &entry.path))
            .collect(),
    };

    // Read in walk order; the final UTF-16 sort happens after reading,
    // exactly where JS sorts (`files-lane.mjs:490`).
    let mut entry_rows: Vec<(String, JsonObject)> = Vec::new();
    for entry in selected {
        match &entry.kind {
            WalkEntryKind::Link { target } => {
                entry_rows.push((
                    entry.path.clone(),
                    JsonObject::from([
                        ("path", JsonValue::from(entry.path.clone())),
                        ("kind", JsonValue::from("link")),
                        ("target", JsonValue::from(target.clone())),
                    ]),
                ));
            }
            WalkEntryKind::File { mode, .. } => {
                // THE SIZE RECORDED IS THE LENGTH ACTUALLY HASHED (the
                // conductor correction), not the walk-time belief.
                let captured =
                    read_for_capture(root, &entry.path, sink, request.max_file_bytes, probe)?;
                let mut row = JsonObject::from([
                    ("path", JsonValue::from(entry.path.clone())),
                    ("kind", JsonValue::from("file")),
                    (
                        "size",
                        JsonValue::from(i64::try_from(captured.size).unwrap_or(i64::MAX)),
                    ),
                    ("hash", JsonValue::from(captured.hash)),
                ]);
                // `mode` is included ONLY when the platform observed one —
                // an entry either carries a claim or carries none
                // (`files-lane.mjs:482-487`). NEVER folded into the hash;
                // NO mtime anywhere.
                if let Some(mode) = mode {
                    row.set("mode", JsonValue::from(*mode as i64));
                }
                entry_rows.push((entry.path.clone(), row));
            }
        }
    }
    entry_rows.sort_by(|a, b| utf16_code_unit_cmp(&a.0, &b.0));
    let entries: Vec<JsonValue> = entry_rows
        .into_iter()
        .map(|(_, row)| JsonValue::Object(row))
        .collect();

    let mut skipped_sorted = walked_all.skipped;
    skipped_sorted.sort_by(|a, b| utf16_code_unit_cmp(&a.path, &b.path));
    // RECORDED IN THE MANIFEST, sorted so two captures of the same tree
    // produce the same bytes (`files-lane.mjs:510-515`).
    let skipped: Vec<JsonValue> = skipped_sorted
        .iter()
        .map(|row| {
            JsonValue::Object(JsonObject::from([
                ("path", JsonValue::from(row.path.clone())),
                ("kind", JsonValue::from(row.kind.clone())),
            ]))
        })
        .collect();

    let root_id = match &request.root_id {
        Some(id) => id.clone(),
        None => root_identity(root_path),
    };
    let captured_at = match &request.captured_at {
        Some(ts) => ts.clone(),
        None => iso8601_utc(SystemTime::now()),
    };

    let mut payload = JsonObject::new();
    payload.set("root_id", JsonValue::from(root_id));
    payload.set("captured_at", JsonValue::from(captured_at));
    let mut ignore_object = JsonObject::new();
    ignore_object.set(
        "source",
        match &ignore.source {
            Some(source) => JsonValue::from(source.clone()),
            None => JsonValue::Null,
        },
    );
    ignore_object.set(
        "patterns",
        JsonValue::Array(
            ignore
                .patterns
                .iter()
                .map(|p| JsonValue::from(p.clone()))
                .collect(),
        ),
    );
    payload.set("ignore", JsonValue::Object(ignore_object));
    // OMITTED ENTIRELY WHEN THE CAPTURE WAS WHOLE-ROOT (`:504-508`): `scope`
    // present always means a real narrowing, never a default to read past.
    if let Some(selectors) = &selectors {
        let mut scope_object = JsonObject::new();
        scope_object.set(
            "selectors",
            JsonValue::Array(
                selectors
                    .iter()
                    .map(|s| JsonValue::from(s.clone()))
                    .collect(),
            ),
        );
        payload.set("scope", JsonValue::Object(scope_object));
    }
    payload.set("entries", JsonValue::Array(entries));
    payload.set("skipped", JsonValue::Array(skipped));

    Ok(CaptureOutcome {
        payload: JsonValue::Object(payload),
        notices: capture_notices(&skipped_sorted),
    })
}
