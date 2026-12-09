//! Recovery helpers for attributable removal markers (`gc/<run>/removals/marker.<target>.*.tmp`)
//! and in-place Windows replacing packs (`objects/pack/<stem>.replacing-*.pack`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;

use checkpoint_cas::pack::{pack_replacing_stem, PackFile, RawHash, PACK_DIR};
use checkpoint_format::error::refusal;
use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, PlatformRootedDir};

use super::resolve_entry_kind;

/// Heal any leftover `<stem>.replacing-<pid>-<16hex>.pack` files inside
/// `objects/pack/` left by an interrupted Windows conditional pack replacement.
///
/// - If `objects/pack/<stem>.pack` is absent, verifies the replacing pack and
///   renames it no-replace back to its canonical name so the committed pack is
///   never lost.
/// - If `objects/pack/<stem>.pack` already exists, verifies and flushes it
///   through `verify_existing_pack_file` before removing the redundant replacing
///   copy (clearing any read-only bit first so Windows unlink succeeds).
/// - Refuses `gc/cannot-assess` (or `pack/existing-unverified`) without
///   deleting anything if either file is non-regular, damaged, or unflushable.
pub(super) fn heal_replacing_packs(authority: &PlatformRootedDir) -> Result<(), CheckpointError> {
    let Some(entries) = authority.read_dir_bounded(PACK_DIR, ByteBudget::DIR_ENTRIES)? else {
        return Ok(());
    };
    let mut changed = false;
    for entry in entries {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        let Some(stem) = pack_replacing_stem(name) else {
            continue;
        };
        let rel = format!("{PACK_DIR}/{name}");
        let Some(kind) = resolve_entry_kind(authority, &rel, entry.kind)? else {
            continue;
        };
        if kind != EntryKind::File {
            return Err(refusal(
                "gc/cannot-assess",
                "objects/pack contains a non-regular replacing-pack entry",
                JsonObject::from([("path", JsonValue::from(rel))]),
            ));
        }
        let Some(file) = authority.open_regular_file(&rel)? else {
            continue;
        };
        let pack = PackFile::open(stem.to_string(), file).map_err(|error| {
            refusal(
                "gc/cannot-assess",
                format!("a replacing pack in objects/pack failed validation: {error}"),
                JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
            )
        })?;
        pack.verify_body().map_err(|error| {
            refusal(
                "gc/cannot-assess",
                format!("a replacing pack in objects/pack has a damaged body: {error}"),
                JsonObject::from([("path", JsonValue::from(rel.as_str()))]),
            )
        })?;
        let required: Vec<RawHash> = pack.index.entries.iter().map(|e| e.hash).collect();
        drop(pack);

        let canonical_rel = format!("{PACK_DIR}/{stem}.pack");
        if authority.metadata(&canonical_rel)?.is_none() {
            authority.rename_noreplace(&rel, &canonical_rel)?;
            changed = true;
        } else {
            match crate::publish::verify_existing_pack_file(
                authority,
                &canonical_rel,
                stem,
                &required,
            )? {
                crate::publish::ExistingPackSync::Synced => {
                    // Clear any read-only attribute (Windows) before removing
                    // the redundant duplicate copy.
                    let _ = authority.chmod(&rel, 0o644);
                    authority.remove_entry(&rel)?;
                    changed = true;
                }
                crate::publish::ExistingPackSync::NeedsReplace(_) => {
                    return Err(refusal(
                        "gc/cannot-assess",
                        "canonical pack could not be confirmed durable before cleaning replacing pack",
                        JsonObject::from([
                            ("path", JsonValue::from(canonical_rel)),
                            ("replacing", JsonValue::from(rel)),
                        ]),
                    ));
                }
            }
        }
    }
    if changed {
        authority.sync_directory(PACK_DIR)?;
        #[cfg(target_os = "macos")]
        authority.sync_ancestor_directories(PACK_DIR)?;
    }
    Ok(())
}

/// Scan `gc/<run>/removals/` and validate every entry against `expected` and
/// the attributable removal-marker contract:
///
/// - Any non-UTF-8 or non-regular entry refuses `gc/cannot-assess`.
/// - A 0-byte removal marker (`marker.*` or `marker-*`) is a harmless pre-swap
///   temp file.
/// - A non-empty removal marker MUST be attributable (`marker.<target>.*.tmp`
///   with `target ∈ expected`) AND its bytes MUST cryptographically match
///   `<target>`'s content address (SHA-256 for `blob-<id>`, record ID for
///   `record-<id>`, pack index hash for `pack-<name>`). A foreign file S
///   displaced into a marker before a crash fails this check and refuses
///   `gc/cannot-assess`, so S is never recorded swept or deleted by retention.
/// - When a verified non-empty `marker.<target>.*.tmp` exists and `<target>`
///   itself is ABSENT (Windows crash between move-aside and marker install),
///   the returned map records `target -> marker_rel` so recovery restores that
///   object to its canonical path.
pub(super) fn scan_removals_and_markers(
    authority: &PlatformRootedDir,
    run: &str,
    removals_rel: &str,
    expected: &BTreeSet<String>,
    verb: &str,
) -> Result<BTreeMap<String, String>, CheckpointError> {
    let mut stranded_markers = BTreeMap::new();
    let Some(entries) = authority.read_dir_bounded(removals_rel, ByteBudget::DIR_ENTRIES)? else {
        return Ok(stranded_markers);
    };
    let mut nonempty_markers: Vec<(String, String)> = Vec::new();
    for entry in entries {
        let name = entry.name.to_str().ok_or_else(|| {
            refusal(
                "gc/cannot-assess",
                format!("a pending GC transition has a non-UTF-8 name ({verb})"),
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
                format!("a pending GC run {verb} an unexplained removal transition"),
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    ("kind", JsonValue::from(entry_kind.describe())),
                ]),
            ));
        }
        if let Some(marker_target) = checkpoint_fs::parse_removal_marker_name(name) {
            let Some(meta) = authority.metadata(&rel)? else {
                continue;
            };
            if meta.kind != EntryKind::File {
                return Err(refusal(
                    "gc/cannot-assess",
                    format!("a pending GC run {verb} an unexplained removal transition"),
                    JsonObject::from([
                        ("run", JsonValue::from(run)),
                        ("name", JsonValue::from(name)),
                        ("kind", JsonValue::from(meta.kind.describe())),
                    ]),
                ));
            }
            if meta.len == 0 {
                continue;
            }
            let Some(target) = marker_target.filter(|t| expected.contains(*t)) else {
                return Err(refusal(
                    "gc/cannot-assess",
                    format!("a pending GC run {verb} an unattributable non-empty removal marker"),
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
                format!("a pending GC run {verb} an unexplained removal transition"),
                JsonObject::from([
                    ("run", JsonValue::from(run)),
                    ("name", JsonValue::from(name)),
                    ("kind", JsonValue::from(entry_kind.describe())),
                ]),
            ));
        }
    }
    for (target, marker_rel) in nonempty_markers {
        verify_marker_matches_target(authority, run, &target, &marker_rel)?;
        let target_rel = format!("{removals_rel}/{target}");
        if authority.metadata(&target_rel)?.is_none() {
            if let Some(prev) = stranded_markers.insert(target.clone(), marker_rel.clone()) {
                return Err(refusal(
                    "gc/cannot-assess",
                    "a pending GC run holds multiple displaced markers for one transition",
                    JsonObject::from([
                        ("run", JsonValue::from(run)),
                        ("target", JsonValue::from(target)),
                        ("first", JsonValue::from(prev)),
                        ("second", JsonValue::from(marker_rel)),
                    ]),
                ));
            }
        }
    }
    Ok(stranded_markers)
}

fn verify_marker_matches_target(
    authority: &PlatformRootedDir,
    run: &str,
    target: &str,
    marker_rel: &str,
) -> Result<(), CheckpointError> {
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
        let Some(mut file) = authority.open_regular_file(marker_rel)? else {
            return Err(invalid());
        };
        let mut hasher = checkpoint_format::Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = file.read(&mut buf).map_err(|_| invalid())?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        if hex != id {
            return Err(invalid());
        }
        return Ok(());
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
        return Ok(());
    }
    if let Some(name) = target.strip_prefix("pack-") {
        let Some(file) = authority.open_regular_file(marker_rel)? else {
            return Err(invalid());
        };
        let Ok(pack) = PackFile::open(name.to_string(), file) else {
            return Err(invalid());
        };
        if pack.verify_body().is_err() {
            return Err(invalid());
        }
        return Ok(());
    }
    Err(invalid())
}
