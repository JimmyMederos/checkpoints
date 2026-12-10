//! Record verification, resilient `--list` scanning, and direct/prefix `--ref`
//! resolution for [`StoreRoot`].
//!
//! Every record that is listed as healthy or chosen by `--ref` passes the same
//! verification gate:
//!
//! 1. strict restricted-value-model JSON parse (`parse_json_bytes`),
//! 2. supported schema major (`assert_supported_schema`, major 1),
//! 3. both content and integrity hashes (`verify_record`), and
//! 4. filename binding (`verified_id == filename stem`, else `record/misfiled`).
//!
//! A cryptographically valid record whose filename matches its verified id but
//! sits outside its canonical 2-hex shard — in another directory directly under
//! `records/` (one level deep, such as `records/00/`, `records/4c copy/`, or
//! `records/backup/`) or directly at the top of `records/` (`records/<id>.json`)
//! — stays recoverable: it is returned (and listed as healthy, exit 0) with a
//! stderr warning naming both its actual location and expected shard.

mod resolve;

use std::collections::HashSet;
use std::ffi::OsStr;

use checkpoint_format::records::{assert_supported_schema, verify_record};
use checkpoint_format::{parse_json_bytes, CheckpointError, ErrorKind, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{ByteBudget, DirEntryInfo, EntryKind, PlatformDir};

use super::{
    absent_member_error, cannot_read_records, fs_read_error, is_hex_address, is_hex_shard,
    js_display, require_address, row_from_object, DamagedRecord, RecordListing, RecordRow,
    SkippedCollector, StoreRoot, WalkTracker,
};
use crate::{slice12, RecoverError};

/// Parse and authenticate one record file's bytes against the 64-hex filename
/// it was read from. Wrong-shard placement is NOT a refusal here: callers emit
/// a warning when `shard != &verified_id[..2]` and still recover the record.
pub(super) fn parse_and_verify_record(
    filed_id: &str,
    bytes: &[u8],
) -> Result<RecordRow, RecoverError> {
    let value = parse_json_bytes(bytes).map_err(|err| RecoverError::new(err.to_string()))?;
    assert_supported_schema(&value).map_err(|err| RecoverError::new(err.to_string()))?;
    let JsonValue::Object(object) = value else {
        return Err(RecoverError::new(
            "record/invalid-schema-version: checkpoint record is not a JSON object",
        ));
    };
    verify_record(&object).map_err(|err| RecoverError::new(err.to_string()))?;
    let verified_id = object
        .get("id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| RecoverError::new("record/id-mismatch: verified record has no string id"))?;
    if verified_id != filed_id {
        return Err(RecoverError::new(format!(
            "record/misfiled: the file for checkpoint {filed_id} holds checkpoint {verified_id}"
        )));
    }
    Ok(row_from_object(verified_id, &object))
}

/// If `name` is `<64-lowercase-hex>.json`, return the 64-hex record id.
fn top_level_record_id(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    is_hex_address(stem).then_some(stem)
}

fn wrong_shard_warning(id: &str, actual_shard: &str, rel_path: &str) -> String {
    if actual_shard.is_empty() {
        format!(
            "warning: {} ({rel_path}): filed at the top of records/, expected shard {:?}",
            slice12(id),
            &id[..2]
        )
    } else {
        format!(
            "warning: {} ({rel_path}): filed in shard {actual_shard:?}, expected {:?}",
            slice12(id),
            &id[..2]
        )
    }
}

fn non_utf8_dir_error(records_dir: &str, name: &OsStr, kind: EntryKind) -> RecoverError {
    let lossy = name.to_string_lossy();
    let what = match kind {
        EntryKind::Dir => "directory",
        EntryKind::Symlink => "symlink",
        _ => "entry",
    };
    RecoverError::new(format!(
        "fs/path-invalid: {records_dir}/{lossy}: non-UTF-8 {what} name cannot be scanned safely"
    ))
}

fn plain_non_dir_reason(kind: EntryKind) -> Option<&'static str> {
    match kind {
        EntryKind::File => Some("not a shard directory (fs/type-mismatch: regular file)"),
        EntryKind::Other => Some("not a shard directory (fs/type-mismatch: special file)"),
        EntryKind::Dir | EntryKind::Symlink | EntryKind::Unknown => None,
    }
}

impl StoreRoot {
    /// If a `records/<name>` entry failed `fs/type-mismatch` because it is a
    /// plain non-directory (regular or special file, NOT a symlink), return a
    /// concise reason suitable for a `skipped:` notice on the entry path
    /// itself. Verified via no-follow `metadata` (`lstat`) because Linux
    /// `openat(O_DIRECTORY | O_NOFOLLOW)` reports `ENOTDIR` for symlinks too.
    fn non_symlink_non_dir_reason(
        &self,
        shard_rel: &str,
        err: &CheckpointError,
    ) -> Option<&'static str> {
        if err.code != "fs/type-mismatch" {
            return None;
        }
        match self.root.metadata(shard_rel) {
            Ok(Some(meta)) => plain_non_dir_reason(meta.kind),
            Ok(None) | Err(_) => None,
        }
    }

    /// Same check as [`Self::non_symlink_non_dir_reason`], performed directly
    /// against the held `records/` directory handle so stray non-directory
    /// filenames that would fail `validate_rel_path` (e.g. trailing dot/space)
    /// are still classified cleanly without failing path validation.
    fn non_symlink_non_dir_reason_in(
        &self,
        records_handle: &PlatformDir,
        entry_name: &str,
        entry_rel: &str,
        err: &CheckpointError,
    ) -> Option<&'static str> {
        if err.code != "fs/type-mismatch" {
            return None;
        }
        match self
            .root
            .walk_listed_metadata(records_handle, entry_name, entry_rel)
        {
            Ok(Some(meta)) => plain_non_dir_reason(meta.kind),
            Ok(None) | Err(_) => None,
        }
    }

    /// Open `<store>/records` through the rooted handle and enumerate its
    /// direct entries under the `dir-entries` and walk budgets.
    fn open_records_and_list(
        &self,
        records_dir: &str,
        dir_budget: ByteBudget,
        walk: &mut WalkTracker,
    ) -> Result<(PlatformDir, Vec<DirEntryInfo>), RecoverError> {
        let walk_root = self
            .root
            .walk_root()
            .map_err(|err| cannot_read_records(&self.display, &err))?;
        let records_handle = match self.root.walk_open_dir(&walk_root, "records", "records") {
            Ok(Some(dir)) => dir,
            Ok(None) => return Err(absent_member_error("scandir", records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", records_dir)),
        };
        let entries = match self.root.walk_list(&records_handle, "records", dir_budget) {
            Ok(entries) => entries,
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", records_dir)),
        };
        walk.visit_dir(records_dir)?;
        walk.examine_entries(entries.len(), records_dir)?;
        Ok((records_handle, entries))
    }

    /// Confirm `<store>/records` exists and is a readable real directory.
    /// Used when a non-hex ref is given so an absent, unreadable, or symlinked
    /// `records/` reports its own error rather than `no record matching <ref>`.
    fn ensure_records_dir_exists(&self) -> Result<(), RecoverError> {
        let records_dir = format!("{}/records", self.display.display());
        let walk_root = self
            .root
            .walk_root()
            .map_err(|err| cannot_read_records(&self.display, &err))?;
        match self.root.walk_open_dir(&walk_root, "records", "records") {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => Err(cannot_read_records(&self.display, &err)),
            Err(err) => Err(fs_read_error(&err, "scandir", &records_dir)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_one_record_file(
        &self,
        policy: &BudgetPolicy,
        walk: &mut WalkTracker,
        shard_name: &str,
        id: &str,
        record_rel: String,
        record_display: &str,
        rows: &mut Vec<RecordRow>,
        seen_valid_ids: &mut HashSet<String>,
        warnings: &mut Vec<String>,
        damaged: &mut Vec<DamagedRecord>,
    ) -> Result<(), RecoverError> {
        let bytes = match self
            .root
            .read_file_bounded(&record_rel, policy.apply(ByteBudget::RECORD))
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                walk.accept_record(0, record_display)?;
                damaged.push(DamagedRecord {
                    id: Some(id.to_string()),
                    rel_path: record_rel,
                    error: absent_member_error("read", record_display).message,
                });
                return Ok(());
            }
            Err(err) => {
                walk.accept_record(0, record_display)?;
                damaged.push(DamagedRecord {
                    id: Some(id.to_string()),
                    rel_path: record_rel,
                    error: fs_read_error(&err, "read", record_display).message,
                });
                return Ok(());
            }
        };
        walk.accept_record(bytes.len(), record_display)?;
        match parse_and_verify_record(id, &bytes) {
            Ok(row) => {
                if shard_name != &id[..2] {
                    warnings.push(wrong_shard_warning(id, shard_name, &record_rel));
                }
                if seen_valid_ids.insert(row.id.clone()) {
                    rows.push(row);
                }
            }
            Err(err) => damaged.push(DamagedRecord {
                id: Some(id.to_string()),
                rel_path: record_rel,
                error: err.message,
            }),
        }
        Ok(())
    }

    /// Resilient `<store>/records` walk used by `--list`:
    ///
    /// - Missing, unreadable, or non-directory `records/`, and any traversal
    ///   budget exhaustion (`dir-entries`, `walk-*`), fail fatally (`Err`).
    /// - Every real directory directly under `records/` (one level deep,
    ///   whether named as a 2-hex shard or renamed such as `records/4c copy/`
    ///   or `records/backup/`) and any top-level `records/<64-hex>.json` plain
    ///   record file is scanned.
    /// - Stray non-directory files directly under `records/` with non-2-hex,
    ///   non-record names (such as `.DS_Store` or `README.txt`) and non-record
    ///   entries inside directories (non-`.json` files, nested subdirectories,
    ///   or macOS `._*` AppleDouble dotfiles) are recorded via
    ///   [`SkippedCollector`] without failing.
    /// - Valid records filed outside their canonical 2-hex shard (in another
    ///   directory directly under `records/` or at the top of `records/`)
    ///   remain healthy and recoverable: they appear in `rows` (deduplicated
    ///   by verified id) with a stderr warning naming both their actual
    ///   location and expected shard, and do not mark the listing damaged.
    /// - Unreadable, symlinked, or non-UTF-8 directories directly under
    ///   `records/`, plain non-directory files occupying a 2-hex shard name
    ///   (such as a file at `records/4c`), malformed `.json` record filenames
    ///   (refused before path construction), unreadable/symlinked/oversized
    ///   record files, and records that fail JSON parsing, schema major,
    ///   `verify_record`, or filename binding are recorded in `damaged`, while
    ///   all healthy records still appear in `rows`.
    pub fn scan_records(&self, policy: &BudgetPolicy) -> Result<RecordListing, RecoverError> {
        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let (records_handle, entries) =
            self.open_records_and_list(&records_dir, dir_budget, &mut walk)?;

        let mut rows = Vec::new();
        let mut seen_valid_ids: HashSet<String> = HashSet::new();
        let mut warnings = Vec::new();
        let mut damaged = Vec::new();
        let mut skipped = SkippedCollector::default();

        for entry in entries {
            let Some(shard_name) = entry.name.to_str() else {
                let lossy_rel = format!("records/{}", entry.name.to_string_lossy());
                if matches!(entry.kind, EntryKind::File | EntryKind::Other) {
                    skipped.push(lossy_rel, "non-UTF-8 non-directory entry");
                } else {
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: lossy_rel,
                        error: non_utf8_dir_error(&records_dir, &entry.name, entry.kind).message,
                    });
                }
                continue;
            };
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let shard_handle =
                match self
                    .root
                    .walk_open_listed_dir(&records_handle, shard_name, &shard_rel)
                {
                    Ok(Some(dir)) => dir,
                    Ok(None) => {
                        damaged.push(DamagedRecord {
                            id: None,
                            rel_path: shard_rel,
                            error: absent_member_error("scandir", &shard_display).message,
                        });
                        continue;
                    }
                    Err(err) => {
                        if let Some(reason) = self.non_symlink_non_dir_reason_in(
                            &records_handle,
                            shard_name,
                            &shard_rel,
                            &err,
                        ) {
                            if let Some(id) = top_level_record_id(shard_name) {
                                self.scan_one_record_file(
                                    policy,
                                    &mut walk,
                                    "",
                                    id,
                                    shard_rel,
                                    &shard_display,
                                    &mut rows,
                                    &mut seen_valid_ids,
                                    &mut warnings,
                                    &mut damaged,
                                )?;
                            } else if is_hex_shard(shard_name) {
                                // A plain file occupying a 2-hex shard slot is
                                // reported damaged by `--list` (N3).
                                damaged.push(DamagedRecord {
                                    id: None,
                                    rel_path: shard_rel,
                                    error: fs_read_error(&err, "scandir", &shard_display).message,
                                });
                            } else {
                                skipped.push(shard_rel, reason);
                            }
                            continue;
                        }
                        damaged.push(DamagedRecord {
                            id: None,
                            rel_path: shard_rel,
                            error: fs_read_error(&err, "scandir", &shard_display).message,
                        });
                        continue;
                    }
                };
            let files = match self.root.walk_list(&shard_handle, &shard_rel, dir_budget) {
                Ok(files) => files,
                Err(err) if err.code == "fs/budget-exceeded" => {
                    return Err(fs_read_error(&err, "scandir", &shard_display));
                }
                Err(err) => {
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: shard_rel,
                        error: fs_read_error(&err, "scandir", &shard_display).message,
                    });
                    continue;
                }
            };
            walk.visit_dir(&shard_display)?;
            walk.examine_entries(files.len(), &shard_display)?;

            for file in files {
                let Some(name) = file.name.to_str() else {
                    skipped.push(
                        format!("{shard_rel}/{}", file.name.to_string_lossy()),
                        "not a record file",
                    );
                    continue;
                };
                if !name.ends_with(".json") {
                    skipped.push(format!("{shard_rel}/{name}"), "not a record file");
                    continue;
                }
                if name.starts_with("._") {
                    skipped.push(format!("{shard_rel}/{name}"), "AppleDouble dotfile");
                    continue;
                }
                let id = &name[..name.len() - 5];
                let record_rel = format!("{shard_rel}/{name}");
                let record_display = format!("{shard_display}/{name}");
                if let Err(err) = require_address("record id", id) {
                    walk.accept_record(0, &record_display)?;
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: record_rel,
                        error: err.message,
                    });
                    continue;
                }
                self.scan_one_record_file(
                    policy,
                    &mut walk,
                    shard_name,
                    id,
                    record_rel,
                    &record_display,
                    &mut rows,
                    &mut seen_valid_ids,
                    &mut warnings,
                    &mut damaged,
                )?;
            }
        }

        // Stable sort by ECMAScript `String(ts)` so equal keys keep read order.
        rows.sort_by_key(|row| js_display(row.ts.as_ref()));
        warnings.sort();
        damaged.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let (skipped, skipped_total) = skipped.into_parts();

        Ok(RecordListing {
            rows,
            warnings,
            damaged,
            skipped,
            skipped_total,
        })
    }

    /// Strict record list: delegates to [`Self::scan_records`] and fails on
    /// the first damaged record or shard while skipping stray non-record
    /// entries. Preserves the strict library contract for callers that want an
    /// all-or-nothing listing (such as containment race harnesses).
    pub fn list_records(&self, policy: &BudgetPolicy) -> Result<Vec<RecordRow>, RecoverError> {
        let listing = self.scan_records(policy)?;
        if let Some(first) = listing.damaged.first() {
            return Err(RecoverError::new(first.error.clone()));
        }
        Ok(listing.rows)
    }
}
