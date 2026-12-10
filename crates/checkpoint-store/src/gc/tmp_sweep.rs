//! Leftover staging files under `tmp/`.
//!
//! Every object, pack and record is written to a private file under `tmp/`
//! and renamed into place; a crash (or a kill) between the two leaves the
//! staging file behind, and a pack's can be hundreds of megabytes. Nothing
//! else removes them, so GC does, under its lock, with three limits:
//!
//! * only names the engine's own staging generator produces
//!   (`<label>-<pid hex>-<16 hex>.tmp`), and never the lock protocol's
//!   (`lock*`) files, which are recovery input for the lock code;
//! * only regular files older than [`STALE_AFTER_MS`]. A save captures
//!   OUTSIDE the store lock, so a live save's staging files can exist while
//!   GC runs; any write refreshes the mtime, and a day without one is a dead
//!   writer, not a slow one;
//! * only through the rooted authority: the file is witnessed no-follow,
//!   moved to a transition name inside `tmp/` (identity re-checked against
//!   the witnessed handle), emptied, then unlinked.
//!
//! This is housekeeping: a file it cannot remove is reported and left, and
//! never fails the collection.

use checkpoint_format::{CheckpointError, JsonObject, JsonValue};
use checkpoint_fs::{ByteBudget, EntryKind, FileObservation, PlatformRootedDir};

/// A staging file this old has no live writer.
pub(crate) const STALE_AFTER_MS: f64 = 24.0 * 3_600_000.0;

pub(crate) struct Stale {
    pub name: String,
    pub bytes: u64,
    pub age_ms: f64,
    observed: FileObservation,
}

#[derive(Default)]
pub(crate) struct TmpReport {
    /// Stale staging files found (preview) or removed (sweep).
    pub stale: Vec<Stale>,
    /// Names left in place, with the reason.
    pub skipped: Vec<(String, String)>,
    pub swept: bool,
}

impl TmpReport {
    pub(crate) fn is_empty(&self) -> bool {
        self.stale.is_empty() && self.skipped.is_empty()
    }

    fn bytes(&self) -> u64 {
        self.stale.iter().map(|row| row.bytes).sum()
    }

    pub(crate) fn payload(&self) -> JsonValue {
        let files = self
            .stale
            .iter()
            .map(|row| {
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(row.name.as_str())),
                    ("bytes", JsonValue::Int(row.bytes as i64)),
                    ("age_ms", JsonValue::Int(row.age_ms as i64)),
                ]))
            })
            .collect();
        let skipped = self
            .skipped
            .iter()
            .map(|(name, reason)| {
                JsonValue::Object(JsonObject::from([
                    ("name", JsonValue::from(name.as_str())),
                    ("reason", JsonValue::from(reason.as_str())),
                ]))
            })
            .collect();
        JsonValue::Object(JsonObject::from([
            ("swept", JsonValue::Bool(self.swept)),
            ("min_age_ms", JsonValue::Int(STALE_AFTER_MS as i64)),
            ("files", JsonValue::Array(files)),
            ("bytes", JsonValue::Int(self.bytes() as i64)),
            ("skipped", JsonValue::Array(skipped)),
        ]))
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let hours = (STALE_AFTER_MS / 3_600_000.0) as u64;
        if !self.stale.is_empty() {
            lines.push(if self.swept {
                format!(
                    "Removed {} leftover staging file(s) from tmp/, {} bytes (older than {hours} hours; a crashed save left them).",
                    self.stale.len(),
                    self.bytes(),
                )
            } else {
                format!(
                    "{} leftover staging file(s) in tmp/, {} bytes, older than {hours} hours; --yes removes them.",
                    self.stale.len(),
                    self.bytes(),
                )
            });
        }
        for (name, reason) in &self.skipped {
            lines.push(format!("-- kept tmp/{name} ({reason})."));
        }
        lines
    }
}

/// Is `name` an ordinary engine staging file (`<label>-<pid hex>-<16 hex>.tmp`,
/// label non-empty `[a-z0-9-]` and not a lock-protocol file)?
fn is_plain_engine_staging_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".tmp") else {
        return false;
    };
    let mut parts = stem.rsplitn(3, '-');
    let (Some(random), Some(pid), Some(label)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let lower_hex = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    random.len() == 16
        && lower_hex(random)
        && lower_hex(pid)
        && pid.len() <= 8
        && !label.is_empty()
        && !label.starts_with("lock")
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Is `name` either an ordinary engine staging file OR a leftover attributable
/// removal marker created by `tmp_sweep` itself while finishing a `swept-*.tmp`
/// transition (`marker.swept-<pid>-<16 hex>.tmp.<pid2>-<16 hex>.tmp`)?
pub(crate) fn is_engine_staging_name(name: &str) -> bool {
    if is_plain_engine_staging_name(name) {
        return true;
    }
    matches!(
        checkpoint_fs::parse_removal_marker_name(name),
        Some(Some(target)) if is_swept_husk_name(target)
    )
}

/// Is `name` exactly a `tmp_sweep` husk, `swept-<pid hex>-<16 hex>.tmp`
/// (not merely an engine staging name whose label starts with `swept-`,
/// such as `swept-extra-<pid>-<16 hex>.tmp`)?
fn is_swept_husk_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix("swept-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
    else {
        return false;
    };
    let Some((pid, random)) = stem.split_once('-') else {
        return false;
    };
    let lower_hex = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    pid.len() <= 8 && lower_hex(pid) && random.len() == 16 && lower_hex(random)
}

/// The stale staging files of `tmp/`. Never fails: trouble is a `skipped`
/// row.
pub(crate) fn find(authority: &PlatformRootedDir, now: f64) -> TmpReport {
    let mut report = TmpReport::default();
    let entries = match authority.read_dir_bounded("tmp", ByteBudget::DIR_ENTRIES) {
        Ok(Some(entries)) => entries,
        Ok(None) => return report,
        Err(error) => {
            report
                .skipped
                .push(("tmp".to_string(), format!("unreadable: {}", error.code)));
            return report;
        }
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        if !matches!(entry.kind, EntryKind::File | EntryKind::Unknown) {
            continue;
        }
        let Ok(name) = entry.name.into_string() else {
            continue;
        };
        if !is_engine_staging_name(&name) {
            continue;
        }
        if entry.kind == EntryKind::Unknown {
            match authority.metadata(&format!("tmp/{name}")) {
                Ok(Some(meta)) if meta.kind == EntryKind::File => {}
                Ok(Some(_)) | Ok(None) => continue,
                Err(error) => {
                    report
                        .skipped
                        .push((name, format!("unreadable: {}", error.code)));
                    continue;
                }
            }
        }
        names.push(name);
    }
    names.sort();
    for name in names {
        match authority.witness_regular_file(&format!("tmp/{name}")) {
            Ok(Some(witness)) => {
                let Some(age_ms) = super::plan::age_ms(now, witness.modified_ms()) else {
                    report.skipped.push((name, "non-finite age".to_string()));
                    continue;
                };
                if age_ms >= STALE_AFTER_MS {
                    report.stale.push(Stale {
                        bytes: witness.len(),
                        age_ms,
                        observed: witness.observation(),
                        name,
                    });
                }
            }
            Ok(None) => {}
            Err(error) => report
                .skipped
                .push((name, format!("unreadable: {}", error.code))),
        }
    }
    report
}

fn remove_one(
    authority: &PlatformRootedDir,
    row: &Stale,
    transition: &str,
) -> Result<bool, CheckpointError> {
    let rel = format!("tmp/{}", row.name);
    let Some(witness) = authority.witness_observed(&rel, &row.observed)? else {
        return Ok(false);
    };
    let Some(staged) = authority.stage_witnessed_removal(&rel, transition, &witness)? else {
        return Ok(false);
    };
    authority.finish_staged_removal(&staged)?;
    let _ = authority.unlink_staged_removal(transition, &staged);
    Ok(true)
}

fn fresh_swept_transition(source_name: &str) -> Result<String, CheckpointError> {
    let source = crate::rand::default_source();
    let mut name = crate::rand::try_staging_name(source.as_ref(), "swept")?;
    if name == source_name {
        name = crate::rand::try_staging_name(source.as_ref(), "swept")?;
    }
    Ok(format!("tmp/{name}"))
}

/// Remove what [`find`] found. Per-file trouble leaves the file and is
/// reported; losing the store binding is the only error.
pub(crate) fn sweep(
    authority: &PlatformRootedDir,
    mut report: TmpReport,
) -> Result<TmpReport, CheckpointError> {
    let mut removed = Vec::new();
    for row in std::mem::take(&mut report.stale) {
        authority.revalidate_binding()?;
        // Mint a fresh staging-shaped transition name (label `swept`) so
        // reclaiming a leftover `swept-*.tmp` husk never targets itself, and
        // a crash between its steps leaves a husk a later sweep reclaims.
        let transition = match fresh_swept_transition(&row.name) {
            Ok(transition) => transition,
            Err(error) => {
                report
                    .skipped
                    .push((row.name, format!("not removed: {}", error.code)));
                continue;
            }
        };
        match remove_one(authority, &row, &transition) {
            Ok(true) => removed.push(row),
            Ok(false) => {}
            Err(error) if error.code == "fs/removal-recovery-failed" => {
                report.skipped.push((row.name, error.to_string()));
            }
            Err(error) => report
                .skipped
                .push((row.name, format!("not removed: {}", error.code))),
        }
    }
    report.stale = removed;
    report.swept = true;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::is_engine_staging_name;

    #[test]
    fn only_the_engines_staging_names_qualify() {
        for good in [
            "pack-1a2b-0123456789abcdef.tmp",
            "files-3039-ffffffffffffffff.tmp",
            "big-lane-blob-1-0123456789abcdef.tmp",
            "write-7f-0123456789abcdef.tmp",
            "marker.swept-1a2b-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-12345678-0123456789abcdef.tmp.7f-fedcba9876543210.tmp",
        ] {
            assert!(is_engine_staging_name(good), "{good}");
        }
        for bad in [
            "lock-1a2b-0123456789abcdef.tmp",
            "lock-release-1a2b-0123456789abcdef.tmp",
            "lock-reclaim-1a2b-0123456789abcdef.tmp",
            "pack-1a2b-0123456789abcdef",
            "pack-1a2b-0123456789abcde.tmp",
            "pack-XYZ-0123456789abcdef.tmp",
            "-1a2b-0123456789abcdef.tmp",
            "pack-0123456789abcdef.tmp",
            "write-probe.tmp",
            "Pack-1a2b-0123456789abcdef.tmp",
            "pack-1a2b-0123456789ABCDEF.tmp",
            "notes.txt",
            // Only `tmp_sweep`'s own husks: an engine staging name whose
            // label merely starts with `swept-` is not one.
            "marker.swept-extra-1a2b-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-1a2b-cafe-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-123456789-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-1a2b-0123456789abcde.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-1a2b-0123456789ABCDEF.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept--0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-1a2b-0123456789abcdef.2c3d-fedcba9876543210.tmp",
            "marker.pack-1a2b-0123456789abcdef.tmp.2c3d-fedcba9876543210.tmp",
            "marker.swept-1a2b-0123456789abcdef.tmp.2c3d-fedcba987654321.tmp",
        ] {
            assert!(!is_engine_staging_name(bad), "{bad}");
        }
    }
}
