//! Recovery helpers for attributable removal markers
//! (`gc/<run>/removals/marker.<target>.*.tmp`).

use std::collections::{BTreeMap, BTreeSet};

use checkpoint_cas::pack::PackFile;
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, FileId, PlatformRootedDir};

use super::resolve_entry_kind;

/// Transition name for the canonical 0-byte empty blob (`sha256("")`).
const EMPTY_BLOB_TARGET: &str =
    "blob-e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Result of a single scan of `gc/<run>/removals/`, caching validated stranded
/// markers so recovery never re-reads or re-hashes them.
pub(super) struct ScannedMarkers {
    /// Stranded loose blob/record markers (`target -> (marker_rel, bytes)`)
    /// where `<target>` itself is absent: already read under `ByteBudget` and
    /// cryptographically verified once.
    pub(super) stranded_objects: BTreeMap<String, (String, Vec<u8>)>,
    /// Stranded pack markers (`pack-<name> -> (marker_rel, opened_pack)`) where
    /// `<target>` itself is absent: already opened and index-verified once via
    /// `PackFile::open` (body integrity is verified once in `recovery.rs` so
    /// body-damaged packs route to `salvage_pack`).
    pub(super) stranded_packs: BTreeMap<String, (String, PackFile)>,
    /// Verified marker names and `FileId`s observed during Pass 1 so Pass 2
    /// (`verify_no_new_removals_or_markers`) does not re-hash unchanged files.
    seen_markers: BTreeMap<String, FileId>,
}

enum VerifiedMarker {
    Object(Vec<u8>),
    Pack(PackFile),
}

/// Scan `gc/<run>/removals/` once and validate every entry against `expected`
/// and the attributable removal-marker contract:
///
/// - Any non-UTF-8 or non-regular entry refuses `gc/cannot-assess`.
/// - A 0-byte removal marker (`marker.*` or `marker-*`) is a harmless pre-swap
///   temp file, EXCEPT for the canonical 0-byte empty blob (`EMPTY_BLOB_TARGET`)
///   when `blob-e3b0...` itself is absent — in that case recovery restores the
///   0-byte empty blob (collapsing multiple 0-byte markers for it, since
///   Windows has both the pre-swap marker and the moved-aside empty blob).
/// - A non-empty removal marker MUST be attributable (`marker.<target>.*.tmp`
///   with `target ∈ expected`) AND match `<target>`'s content address (bounded
///   `ByteBudget::FILES_CONTENT` SHA-256 for `blob-<id>`, `ByteBudget::RECORD`
///   record ID for `record-<id>`, `PackFile::open` index hash for `pack-<name>`).
///   A foreign file S displaced into a marker before a crash fails this check
///   and refuses `gc/cannot-assess`, so S is never recorded swept or deleted.
pub(super) fn scan_removals_and_markers(
    authority: &PlatformRootedDir,
    run: &str,
    removals_rel: &str,
    expected: &BTreeSet<String>,
) -> Result<ScannedMarkers, CheckpointError> {
    let mut result = ScannedMarkers {
        stranded_objects: BTreeMap::new(),
        stranded_packs: BTreeMap::new(),
        seen_markers: BTreeMap::new(),
    };
    let Some(entries) = authority.read_dir_bounded(removals_rel, ByteBudget::DIR_ENTRIES)? else {
        return Ok(result);
    };
    let mut nonempty_markers: Vec<(String, String)> = Vec::new();
    let mut empty_blob_markers: Vec<String> = Vec::new();
    for entry in entries {
        let name = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                "a pending GC transition has a non-UTF-8 name (contains)",
                JsonObject::from([("run", JsonValue::from(run))]),
            )
        })?;
        let rel = format!("{removals_rel}/{name}");
        let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
            continue;
        };
        if entry_kind != EntryKind::File {
            return Err(refusal(
                "gc/cannot-assess",
                "a pending GC run contains an unexplained removal transition",
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    ("kind", JsonValue::from(entry_kind.describe())),
                ]),
            ));
        }
        if let Some(marker_target) = checkpoint_fs::parse_removal_marker_name(name) {
            let Some(file) = authority.open_regular_file(&rel)? else {
                continue;
            };
            let meta = file
                .metadata()
                .map_err(|e| checkpoint_fs::error::io(e, "fstat removal marker", &rel))?;
            let id = checkpoint_fs::file_id(&file)
                .map_err(|e| checkpoint_fs::error::io(e, "witness removal marker", &rel))?;
            drop(file);
            result.seen_markers.insert(name.to_string(), id);
            if meta.len() == 0 {
                if marker_target == Some(EMPTY_BLOB_TARGET) && expected.contains(EMPTY_BLOB_TARGET)
                {
                    empty_blob_markers.push(rel);
                }
                continue;
            }
            let Some(target) = marker_target.filter(|t| expected.contains(*t)) else {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a pending GC run contains an unattributable non-empty removal marker",
                    JsonObject::from([
                        ("run", JsonValue::from(run)),
                        ("name", JsonValue::from(name)),
                    ]),
                ));
            };
            nonempty_markers.push((target.to_string(), rel));
            continue;
        }
        if !expected.contains(name) {
            return Err(refusal(
                "gc/cannot-assess",
                "a pending GC run contains an unexplained removal transition",
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    ("kind", JsonValue::from(entry_kind.describe())),
                ]),
            ));
        }
    }

    for (target, marker_rel) in nonempty_markers {
        let verified = verify_marker_matches_target(authority, run, &target, &marker_rel)?;
        let target_rel = format!("{removals_rel}/{target}");
        if authority.metadata(&target_rel)?.is_none() {
            match verified {
                VerifiedMarker::Object(bytes) => {
                    if let Some((prev, _)) = result
                        .stranded_objects
                        .insert(target.clone(), (marker_rel.clone(), bytes))
                    {
                        return Err(duplicate_marker_refusal(run, &target, &prev, &marker_rel));
                    }
                }
                VerifiedMarker::Pack(pack) => {
                    if let Some((prev, _)) = result
                        .stranded_packs
                        .insert(target.clone(), (marker_rel.clone(), pack))
                    {
                        return Err(duplicate_marker_refusal(run, &target, &prev, &marker_rel));
                    }
                }
            }
        }
    }

    if !empty_blob_markers.is_empty() {
        let target_rel = format!("{removals_rel}/{EMPTY_BLOB_TARGET}");
        if authority.metadata(&target_rel)?.is_none() {
            // Multiple 0-byte markers for the canonical empty blob are all
            // byte-identical (`b""`); collapse them into one restore.
            let first = empty_blob_markers.remove(0);
            result
                .stranded_objects
                .entry(EMPTY_BLOB_TARGET.to_string())
                .or_insert((first, Vec::new()));
        }
    }

    Ok(result)
}

/// Re-check `gc/<run>/removals/` after the run's read loop to catch any
/// unexplained entry or tampered marker that arrived mid-recovery, WITHOUT
/// re-hashing markers whose `(name, FileId)` were already verified in Pass 1.
pub(super) fn verify_no_new_removals_or_markers(
    authority: &PlatformRootedDir,
    run: &str,
    removals_rel: &str,
    expected: &BTreeSet<String>,
    scanned: &ScannedMarkers,
) -> Result<(), CheckpointError> {
    let Some(entries) = authority.read_dir_bounded(removals_rel, ByteBudget::DIR_ENTRIES)? else {
        return Ok(());
    };
    for entry in entries {
        let name = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                "a pending GC transition has a non-UTF-8 name (gained)",
                JsonObject::from([("run", JsonValue::from(run))]),
            )
        })?;
        let rel = format!("{removals_rel}/{name}");
        let Some(entry_kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
            continue;
        };
        if entry_kind != EntryKind::File {
            return Err(refusal(
                "gc/cannot-assess",
                "a pending GC run gained an unexplained removal transition",
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    ("kind", JsonValue::from(entry_kind.describe())),
                ]),
            ));
        }
        if let Some(marker_target) = checkpoint_fs::parse_removal_marker_name(name) {
            let Some(file) = authority.open_regular_file(&rel)? else {
                continue;
            };
            let id = checkpoint_fs::file_id(&file)
                .map_err(|e| checkpoint_fs::error::io(e, "re-witness removal marker", &rel))?;
            if scanned.seen_markers.get(name) == Some(&id) {
                continue;
            }
            let len = file
                .metadata()
                .map_err(|e| checkpoint_fs::error::io(e, "fstat removal marker", &rel))?
                .len();
            drop(file);
            if len == 0 {
                continue;
            }
            let Some(target) = marker_target.filter(|t| expected.contains(*t)) else {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a pending GC run gained an unattributable non-empty removal marker",
                    JsonObject::from([
                        ("run", JsonValue::from(run)),
                        ("name", JsonValue::from(name)),
                    ]),
                ));
            };
            let _ = verify_marker_matches_target(authority, run, target, &rel)?;
            continue;
        }
        if !expected.contains(name) {
            return Err(refusal(
                "gc/cannot-assess",
                "a pending GC run gained an unexplained removal transition",
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    ("kind", JsonValue::from(entry_kind.describe())),
                ]),
            ));
        }
    }
    Ok(())
}

fn duplicate_marker_refusal(run: &str, target: &str, first: &str, second: &str) -> CheckpointError {
    refusal(
        "gc/cannot-assess",
        "a pending GC run holds multiple displaced markers for one transition",
        JsonObject::from([
            ("run", JsonValue::from(run)),
            ("target", JsonValue::from(target)),
            ("first", JsonValue::from(first)),
            ("second", JsonValue::from(second)),
        ]),
    )
}

fn verify_marker_matches_target(
    authority: &PlatformRootedDir,
    run: &str,
    target: &str,
    marker_rel: &str,
) -> Result<VerifiedMarker, CheckpointError> {
    let invalid = || {
        refusal(
            "gc/cannot-assess",
            "a non-empty removal marker does not match its claimed content address",
            JsonObject::from([
                ("run", JsonValue::from(run)),
                ("target", JsonValue::from(target)),
                ("path", JsonValue::from(marker_rel)),
            ]),
        )
    };
    if let Some(id) = target.strip_prefix("blob-") {
        let Some(bytes) = authority.read_file_bounded(marker_rel, ByteBudget::FILES_CONTENT)?
        else {
            return Err(invalid());
        };
        if checkpoint_format::sha256_hex(&bytes) != id {
            return Err(invalid());
        }
        return Ok(VerifiedMarker::Object(bytes));
    }
    if let Some(id) = target.strip_prefix("record-") {
        let Some(bytes) = authority.read_file_bounded(marker_rel, ByteBudget::RECORD)? else {
            return Err(invalid());
        };
        let valid = std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| checkpoint_format::records::decode_record(text).ok())
            .is_some_and(|record| record.id().as_str() == id);
        if !valid {
            return Err(invalid());
        }
        return Ok(VerifiedMarker::Object(bytes));
    }
    if let Some(name) = target.strip_prefix("pack-") {
        let Some(file) = authority.open_regular_file(marker_rel)? else {
            return Err(invalid());
        };
        // Validate the pack's header, footer, and index hash against `name`
        // (matching `recovery.rs`'s `pack-<name>` check). Body verification
        // happens once in `recovery.rs` so a body-damaged pack routes to
        // `salvage_pack` rather than wedging with `gc/cannot-assess`.
        let Ok(pack) = PackFile::open(name.to_string(), file) else {
            return Err(invalid());
        };
        return Ok(VerifiedMarker::Pack(pack));
    }
    Err(invalid())
}
