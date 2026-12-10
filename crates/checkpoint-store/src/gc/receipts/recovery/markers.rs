//! Recovery helpers for attributable removal markers
//! (`gc/<run>/removals/marker.<target>.*.tmp`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;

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
    /// Every marker Pass 1 saw (verified or 0-byte), by name, with the
    /// [`MarkerStamp`] read from the handle it was judged through. Pass 2
    /// (`verify_no_new_removals_or_markers`) refuses any marker that is not
    /// here or whose stamp differs, so it never has to re-hash.
    seen_markers: BTreeMap<String, MarkerStamp>,
}

/// What a write to a marker changes: its identity, its length and its
/// modification time (and, on Unix, its inode change time, which also moves
/// when the modification time is set back). The same name with an equal stamp
/// is the file Pass 1 judged, unchanged; anything else is new to this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarkerStamp {
    id: FileId,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
}

fn marker_stamp(file: &File, rel: &str) -> Result<MarkerStamp, CheckpointError> {
    let meta = file
        .metadata()
        .map_err(|e| checkpoint_fs::error::io(e, "fstat removal marker", rel))?;
    let id = checkpoint_fs::file_id(file)
        .map_err(|e| checkpoint_fs::error::io(e, "witness removal marker", rel))?;
    Ok(MarkerStamp {
        id,
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        changed: {
            use std::os::unix::fs::MetadataExt;
            (meta.ctime(), meta.ctime_nsec())
        },
    })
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
    let mut nonempty_markers: Vec<(String, String, File, u64)> = Vec::new();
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
            let stamp = marker_stamp(&file, &rel)?;
            result.seen_markers.insert(name.to_string(), stamp);
            if stamp.len == 0 {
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
            // Judged later through THIS handle: the bytes verified are the
            // bytes of the file whose stamp Pass 2 compares.
            nonempty_markers.push((target.to_string(), rel, file, stamp.len));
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

    for (target, marker_rel, file, len) in nonempty_markers {
        let verified = verify_marker_matches_target(file, len, run, &target, &marker_rel)?;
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
/// unexplained entry or marker that arrived or changed mid-recovery. A marker
/// counts as unchanged only under the name Pass 1 saw it with an equal
/// [`MarkerStamp`]; any other marker (new, re-created, written in place, or a
/// 0-byte one, which could be a stranded empty blob nobody planned to restore)
/// refuses `gc/cannot-assess`: Pass 1's plan no longer describes the run, and
/// closing it now could record a restorable object as swept or leave foreign
/// bytes for pruning.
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
        if checkpoint_fs::is_removal_marker_name(name) {
            let Some(file) = authority.open_regular_file(&rel)? else {
                continue;
            };
            let stamp = marker_stamp(&file, &rel)?;
            if scanned.seen_markers.get(name) == Some(&stamp) {
                continue;
            }
            return Err(refusal(
                "gc/cannot-assess",
                "a removal marker appeared or changed while recovery was assessing the run",
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    (
                        "seen",
                        JsonValue::from(if scanned.seen_markers.contains_key(name) {
                            "changed"
                        } else {
                            "new"
                        }),
                    ),
                ]),
            ));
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

/// Judge a non-empty marker through the handle Pass 1 stamped it by (never a
/// fresh open by path, which could name another file by now).
fn verify_marker_matches_target(
    mut file: File,
    len: u64,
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
        let bytes = read_marker_bounded(&mut file, len, ByteBudget::FILES_CONTENT, marker_rel)?;
        if checkpoint_format::sha256_hex(&bytes) != id {
            return Err(invalid());
        }
        return Ok(VerifiedMarker::Object(bytes));
    }
    if let Some(id) = target.strip_prefix("record-") {
        let bytes = read_marker_bounded(&mut file, len, ByteBudget::RECORD, marker_rel)?;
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

/// Read a whole marker from its open handle under `budget` (the same ceiling
/// `read_file_bounded` applies by path).
fn read_marker_bounded(
    file: &mut File,
    len: u64,
    budget: ByteBudget,
    rel: &str,
) -> Result<Vec<u8>, CheckpointError> {
    use std::io::{Read, Seek, SeekFrom};
    if len > budget.bytes {
        return Err(checkpoint_fs::error::budget_exceeded(
            rel,
            budget.role,
            len,
            budget.bytes,
        ));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|e| checkpoint_fs::error::io(e, "seek removal marker", rel))?;
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.take(budget.bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| checkpoint_fs::error::io(e, "read removal marker", rel))?;
    if bytes.len() as u64 > budget.bytes {
        return Err(checkpoint_fs::error::budget_exceeded(
            rel,
            budget.role,
            bytes.len() as u64,
            budget.bytes,
        ));
    }
    Ok(bytes)
}
