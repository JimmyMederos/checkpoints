//! Record verification, resilient `--list` scanning, and direct/prefix `--ref`
//! resolution for [`StoreRoot`].
//!
//! Every record that is listed as healthy or chosen by `--ref` passes the same
//! verification gate:
//!
//! 1. strict restricted-value-model JSON parse (`parse_json_bytes`),
//! 2. supported schema major (`assert_supported_schema`, major 1),
//! 3. both content and integrity hashes (`verify_record`), and
//! 4. path binding (`verified_id == filename stem` and `shard == &id[..2]`).
//!
//! Full 64-lowercase-hex `--ref` ids read `records/<id[..2]>/<id>.json`
//! directly without touching any other shard or entry. Prefixes and `--list`
//! skip entries that are not record-shaped (stray files, dotfiles, non-hex
//! shard names) without failing, and isolate unreadable or corrupt records so
//! the rest of the store stays reachable.

use checkpoint_format::records::{assert_supported_schema, verify_record};
use checkpoint_format::{parse_json_bytes, ErrorKind, JsonValue};
use checkpoint_fs::budget::BudgetPolicy;
use checkpoint_fs::{ByteBudget, DirEntryInfo};

use super::{
    absent_member_error, cannot_read_records, fs_read_error, is_hex_address, is_hex_shard,
    js_display, require_address, row_from_object, DamagedRecord, RecordListing, RecordRow,
    ResolvedRecord, SkippedEntry, StoreRoot, WalkTracker,
};
use crate::{slice12, RecoverError};

/// Parse and authenticate one record file's bytes against the shard and
/// 64-hex filename it was read from.
pub(super) fn parse_and_verify_record(
    shard: &str,
    filed_id: &str,
    bytes: &[u8],
) -> Result<RecordRow, RecoverError> {
    let value = parse_json_bytes(bytes).map_err(|err| RecoverError::new(err.to_string()))?;
    assert_supported_schema(&value).map_err(|err| RecoverError::new(err.to_string()))?;
    let JsonValue::Object(object) = value else {
        return Err(RecoverError::new(
            "record/unknown-schema-major: checkpoint record is not a JSON object",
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
    if shard != &filed_id[..2] {
        return Err(RecoverError::new(format!(
            "record/misfiled: checkpoint {filed_id} is filed in shard {shard:?}, expected {:?}",
            &filed_id[..2]
        )));
    }
    Ok(row_from_object(verified_id, &object))
}

/// One 64-hex record filename matched during a prefix scan.
struct Candidate {
    shard: String,
    id: String,
    rel: String,
    display: String,
}

impl StoreRoot {
    /// Confirm `<store>/records` exists and is a readable real directory.
    /// Used when a direct or narrowed lookup observes absence (`Ok(None)`) so
    /// an absent, unreadable, or symlinked `records/` directory reports its
    /// own error rather than `no record matching <ref>`.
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

    /// Resilient `<store>/records` walk used by `--list`:
    ///
    /// - Missing, unreadable, or non-directory `records/`, and any traversal
    ///   budget exhaustion (`dir-entries`, `walk-*`), fail fatally (`Err`).
    /// - Stray non-shard entries at the top of `records/` (such as `.DS_Store`
    ///   or non-2-hex names) and non-record entries inside shards (non-`.json`
    ///   files or macOS `._*` AppleDouble dotfiles) are recorded in `skipped`
    ///   without failing.
    /// - Unreadable/non-directory 2-hex shards, malformed `.json` record
    ///   filenames (refused before path construction), unreadable/symlinked/
    ///   oversized record files, and records that fail JSON parsing, schema
    ///   major, `verify_record`, or filename/shard binding are recorded in
    ///   `damaged`, while all healthy records still appear in `rows`.
    pub fn scan_records(&self, policy: &BudgetPolicy) -> Result<RecordListing, RecoverError> {
        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let shards = match self.root.read_dir_bounded("records", dir_budget) {
            Ok(Some(shards)) => shards,
            Ok(None) => return Err(absent_member_error("scandir", &records_dir)),
            Err(err) if err.kind == ErrorKind::Io => {
                return Err(cannot_read_records(&self.display, &err));
            }
            Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
        };
        walk.visit_dir(&records_dir)?;
        walk.examine_entries(shards.len(), &records_dir)?;

        let mut rows = Vec::new();
        let mut damaged = Vec::new();
        let mut skipped = Vec::new();

        for shard in shards {
            let Some(shard_name) = shard.name.to_str() else {
                skipped.push(SkippedEntry {
                    rel_path: format!("records/{}", shard.name.to_string_lossy()),
                    reason: "not a 2-hex shard directory".to_string(),
                });
                continue;
            };
            if !is_hex_shard(shard_name) {
                skipped.push(SkippedEntry {
                    rel_path: format!("records/{shard_name}"),
                    reason: "not a 2-hex shard directory".to_string(),
                });
                continue;
            }
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let files = match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                Ok(Some(files)) => files,
                Ok(None) => {
                    damaged.push(DamagedRecord {
                        id: None,
                        rel_path: shard_rel,
                        error: absent_member_error("scandir", &shard_display).message,
                    });
                    continue;
                }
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
                    skipped.push(SkippedEntry {
                        rel_path: format!("{shard_rel}/{}", file.name.to_string_lossy()),
                        reason: "not a record file".to_string(),
                    });
                    continue;
                };
                if !name.ends_with(".json") {
                    skipped.push(SkippedEntry {
                        rel_path: format!("{shard_rel}/{name}"),
                        reason: "not a record file".to_string(),
                    });
                    continue;
                }
                if name.starts_with("._") {
                    skipped.push(SkippedEntry {
                        rel_path: format!("{shard_rel}/{name}"),
                        reason: "AppleDouble dotfile".to_string(),
                    });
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
                let bytes = match self
                    .root
                    .read_file_bounded(&record_rel, policy.apply(ByteBudget::RECORD))
                {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        walk.accept_record(0, &record_display)?;
                        damaged.push(DamagedRecord {
                            id: Some(id.to_string()),
                            rel_path: record_rel,
                            error: absent_member_error("read", &record_display).message,
                        });
                        continue;
                    }
                    Err(err) => {
                        walk.accept_record(0, &record_display)?;
                        damaged.push(DamagedRecord {
                            id: Some(id.to_string()),
                            rel_path: record_rel,
                            error: fs_read_error(&err, "read", &record_display).message,
                        });
                        continue;
                    }
                };
                walk.accept_record(bytes.len(), &record_display)?;
                match parse_and_verify_record(shard_name, id, &bytes) {
                    Ok(row) => rows.push(row),
                    Err(err) => damaged.push(DamagedRecord {
                        id: Some(id.to_string()),
                        rel_path: record_rel,
                        error: err.message,
                    }),
                }
            }
        }

        // Stable sort by ECMAScript `String(ts)` so equal keys keep read order.
        rows.sort_by_key(|row| js_display(row.ts.as_ref()));
        damaged.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        skipped.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        Ok(RecordListing {
            rows,
            damaged,
            skipped,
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

    /// Resolve `--ref <reference>` and verify the chosen record.
    ///
    /// - Full 64-lowercase-hex ids read `records/<id[..2]>/<id>.json` directly
    ///   without enumerating `records/` or touching any other file.
    /// - Shorter lowercase-hex prefixes scan only the matching shard (when
    ///   `reference.len() >= 2`) or shards starting with `reference` (when
    ///   shorter), skipping stray entries and unrelated damaged records while
    ///   collecting stderr warnings for entries skipped in scanned directories.
    /// - Non-hex references confirm `records/` is readable and refuse with
    ///   `no record matching <reference>` without constructing any path.
    pub fn resolve_record(
        &self,
        policy: &BudgetPolicy,
        reference: &str,
    ) -> Result<ResolvedRecord, RecoverError> {
        if is_hex_address(reference) {
            return self.read_record_direct(policy, reference);
        }
        self.resolve_record_prefix(policy, reference)
    }

    fn read_record_direct(
        &self,
        policy: &BudgetPolicy,
        id: &str,
    ) -> Result<ResolvedRecord, RecoverError> {
        let shard = &id[..2];
        let rel = format!("records/{shard}/{id}.json");
        let display = format!("{}/{rel}", self.display.display());
        let bytes = match self
            .root
            .read_file_bounded(&rel, policy.apply(ByteBudget::RECORD))
        {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                self.ensure_records_dir_exists()?;
                return Err(RecoverError::new(format!("no record matching {id}")));
            }
            Err(err) => return Err(fs_read_error(&err, "read", &display)),
        };
        let row = parse_and_verify_record(shard, id, &bytes).map_err(|err| {
            RecoverError::new(format!(
                "record {} ({rel}) is damaged: {}",
                slice12(id),
                err.message
            ))
        })?;
        Ok(ResolvedRecord {
            row,
            warnings: Vec::new(),
        })
    }

    fn resolve_record_prefix(
        &self,
        policy: &BudgetPolicy,
        reference: &str,
    ) -> Result<ResolvedRecord, RecoverError> {
        let can_match_hex = reference.len() < 64
            && reference
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
        if !can_match_hex {
            self.ensure_records_dir_exists()?;
            return Err(RecoverError::new(format!("no record matching {reference}")));
        }

        let records_dir = format!("{}/records", self.display.display());
        let mut walk = WalkTracker::new(policy);
        let dir_budget = policy.apply(ByteBudget::DIR_ENTRIES);
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        let mut first_shard_error: Option<RecoverError> = None;

        if reference.len() >= 2 {
            let shard_name = &reference[..2];
            let shard_rel = format!("records/{shard_name}");
            let shard_display = format!("{records_dir}/{shard_name}");
            let files = match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                Ok(Some(files)) => files,
                Ok(None) => {
                    self.ensure_records_dir_exists()?;
                    return Err(RecoverError::new(format!("no record matching {reference}")));
                }
                Err(err) => return Err(fs_read_error(&err, "scandir", &shard_display)),
            };
            walk.visit_dir(&shard_display)?;
            walk.examine_entries(files.len(), &shard_display)?;
            collect_shard_candidates(
                shard_name,
                &shard_rel,
                &shard_display,
                &files,
                reference,
                &mut candidates,
                &mut warnings,
            );
        } else {
            let shards = match self.root.read_dir_bounded("records", dir_budget) {
                Ok(Some(shards)) => shards,
                Ok(None) => return Err(absent_member_error("scandir", &records_dir)),
                Err(err) if err.kind == ErrorKind::Io => {
                    return Err(cannot_read_records(&self.display, &err));
                }
                Err(err) => return Err(fs_read_error(&err, "scandir", &records_dir)),
            };
            walk.visit_dir(&records_dir)?;
            walk.examine_entries(shards.len(), &records_dir)?;

            for shard in shards {
                let Some(shard_name) = shard.name.to_str() else {
                    warnings.push(
                        SkippedEntry {
                            rel_path: format!("records/{}", shard.name.to_string_lossy()),
                            reason: "not a 2-hex shard directory".to_string(),
                        }
                        .to_string(),
                    );
                    continue;
                };
                if !is_hex_shard(shard_name) {
                    warnings.push(
                        SkippedEntry {
                            rel_path: format!("records/{shard_name}"),
                            reason: "not a 2-hex shard directory".to_string(),
                        }
                        .to_string(),
                    );
                    continue;
                }
                if !shard_name.starts_with(reference) {
                    continue;
                }
                let shard_rel = format!("records/{shard_name}");
                let shard_display = format!("{records_dir}/{shard_name}");
                let files = match self.root.read_dir_bounded(&shard_rel, dir_budget) {
                    Ok(Some(files)) => files,
                    Ok(None) => {
                        let err = absent_member_error("scandir", &shard_display);
                        warnings.push(
                            DamagedRecord {
                                id: None,
                                rel_path: shard_rel,
                                error: err.message.clone(),
                            }
                            .to_string(),
                        );
                        if first_shard_error.is_none() {
                            first_shard_error = Some(err);
                        }
                        continue;
                    }
                    Err(err) if err.code == "fs/budget-exceeded" => {
                        return Err(fs_read_error(&err, "scandir", &shard_display));
                    }
                    Err(err) => {
                        let mapped = fs_read_error(&err, "scandir", &shard_display);
                        warnings.push(
                            DamagedRecord {
                                id: None,
                                rel_path: shard_rel,
                                error: mapped.message.clone(),
                            }
                            .to_string(),
                        );
                        if first_shard_error.is_none() {
                            first_shard_error = Some(mapped);
                        }
                        continue;
                    }
                };
                walk.visit_dir(&shard_display)?;
                walk.examine_entries(files.len(), &shard_display)?;
                collect_shard_candidates(
                    shard_name,
                    &shard_rel,
                    &shard_display,
                    &files,
                    reference,
                    &mut candidates,
                    &mut warnings,
                );
            }
        }

        warnings.sort();

        match candidates.len() {
            0 => {
                if let Some(err) = first_shard_error {
                    return Err(err);
                }
                Err(RecoverError::new(format!("no record matching {reference}")))
            }
            1 => {
                let candidate = &candidates[0];
                let bytes = match self
                    .root
                    .read_file_bounded(&candidate.rel, policy.apply(ByteBudget::RECORD))
                {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => return Err(absent_member_error("read", &candidate.display)),
                    Err(err) => return Err(fs_read_error(&err, "read", &candidate.display)),
                };
                walk.accept_record(bytes.len(), &candidate.display)?;
                let row = parse_and_verify_record(&candidate.shard, &candidate.id, &bytes)
                    .map_err(|err| {
                        RecoverError::new(format!(
                            "record {} ({}) is damaged: {}",
                            slice12(&candidate.id),
                            candidate.rel,
                            err.message
                        ))
                    })?;
                Ok(ResolvedRecord { row, warnings })
            }
            n => {
                candidates.sort_by(|a, b| a.id.cmp(&b.id));
                let mut labels = Vec::with_capacity(n);
                for candidate in &candidates {
                    let healthy = match self
                        .root
                        .read_file_bounded(&candidate.rel, policy.apply(ByteBudget::RECORD))
                    {
                        Ok(Some(bytes)) => {
                            walk.accept_record(bytes.len(), &candidate.display)?;
                            parse_and_verify_record(&candidate.shard, &candidate.id, &bytes).is_ok()
                        }
                        Ok(None) | Err(_) => {
                            walk.accept_record(0, &candidate.display)?;
                            false
                        }
                    };
                    if healthy {
                        labels.push(slice12(&candidate.id).to_string());
                    } else {
                        labels.push(format!("{} (damaged)", slice12(&candidate.id)));
                    }
                }
                Err(RecoverError::new(format!(
                    "{reference} matches {n} checkpoints: {}",
                    labels.join(", ")
                )))
            }
        }
    }
}

fn collect_shard_candidates(
    shard_name: &str,
    shard_rel: &str,
    shard_display: &str,
    files: &[DirEntryInfo],
    reference: &str,
    candidates: &mut Vec<Candidate>,
    warnings: &mut Vec<String>,
) {
    for file in files {
        let Some(name) = file.name.to_str() else {
            warnings.push(
                SkippedEntry {
                    rel_path: format!("{shard_rel}/{}", file.name.to_string_lossy()),
                    reason: "not a record file".to_string(),
                }
                .to_string(),
            );
            continue;
        };
        if !name.ends_with(".json") {
            warnings.push(
                SkippedEntry {
                    rel_path: format!("{shard_rel}/{name}"),
                    reason: "not a record file".to_string(),
                }
                .to_string(),
            );
            continue;
        }
        if name.starts_with("._") {
            warnings.push(
                SkippedEntry {
                    rel_path: format!("{shard_rel}/{name}"),
                    reason: "AppleDouble dotfile".to_string(),
                }
                .to_string(),
            );
            continue;
        }
        let id = &name[..name.len() - 5];
        let record_rel = format!("{shard_rel}/{name}");
        if let Err(err) = require_address("record id", id) {
            warnings.push(
                DamagedRecord {
                    id: None,
                    rel_path: record_rel,
                    error: err.message,
                }
                .to_string(),
            );
            continue;
        }
        if &id[..2] != shard_name {
            warnings.push(
                DamagedRecord {
                    id: Some(id.to_string()),
                    rel_path: record_rel,
                    error: format!(
                        "record/misfiled: checkpoint {id} is filed in shard {shard_name:?}, expected {:?}",
                        &id[..2]
                    ),
                }
                .to_string(),
            );
            continue;
        }
        if id.starts_with(reference) {
            candidates.push(Candidate {
                shard: shard_name.to_string(),
                id: id.to_string(),
                rel: record_rel,
                display: format!("{shard_display}/{name}"),
            });
        }
    }
}
